//! The rows a metadata view shows, and which of them are visible.
//!
//! The rows are a pre-order walk of the decoded document: groups, structures,
//! enums, blocks, records and the values inside them. A row's `depth` says
//! where it sits, so collapsing a row hides the rows after it whose depth is
//! greater.
//!
//! Nothing here needs a window, so it can be tested on its own.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use lforge_rage9::psin::pmap;
use lforge_rage9::psin::pso::{
    ArrayElements, Block, Content, Document, Field, FieldValue, PoolEntry, Record, Reference,
    Scalar, Value,
};
use lforge_rage9::rbf0 as rbf;
use lforge_rage9::rpf::names::NameContext;
use lforge_rage9::schema::{Catalog, Resolution};

/// Rows one page materializes. The view keeps every row reachable: a page
/// larger than this is walked on demand, and its rows are appended, so a
/// document with millions of rows never has to be held at once.
pub const PAGE_ROWS: usize = 20_000;
/// Rows one page of a scan or a filtered view walks. Smaller than
/// [`PAGE_ROWS`] because a scan is cancelled between pages, and a cancelled
/// keystroke must not wait for twenty thousand rows.
const SCAN_PAGE: usize = 4_096;
/// The most bytes of an unresolved value the detail line shows.
const MAX_BYTES_SHOWN: usize = 12;

/// How a row reads at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Group and structure headings.
    Normal,
    /// Hashes, offsets and other context.
    Muted,
    /// A resolved name.
    Accent,
    /// Something the decoder could not resolve.
    Warning,
}

/// One line of the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub depth: usize,
    pub label: String,
    pub detail: String,
    /// The text the copy action writes.
    pub copy: String,
    pub expandable: bool,
    pub tone: Tone,
}

/// The rows of one document and what the view says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub rows: Vec<Row>,
    pub status: &'static str,
    pub summary: String,
    pub issues: Vec<String>,
    /// Whether the document holds rows beyond `rows`.
    pub has_more: bool,
    /// The number of document rows this tree covers, pages included. The next
    /// page starts here.
    pub loaded: usize,
}

impl Tree {
    /// The rows to draw: the expanded ones, in order. With a filter, the rows
    /// whose text matches and the ancestors that hold them, whether or not
    /// they are collapsed.
    pub fn visible(&self, collapsed: &HashSet<usize>, filter: &str) -> Vec<usize> {
        let needle = filter.trim().to_lowercase();
        if needle.is_empty() {
            return self.expanded(collapsed);
        }
        // One pass: keep a stack of the open ancestors by depth, so a match
        // marks its ancestors in constant time. Walking back from every match
        // instead is quadratic in the fields one record holds — a real
        // document has records with thousands of them.
        let mut keep = vec![false; self.rows.len()];
        let mut ancestors: Vec<usize> = Vec::new();
        for (index, row) in self.rows.iter().enumerate() {
            while ancestors
                .last()
                .is_some_and(|&at| self.rows[at].depth >= row.depth)
            {
                ancestors.pop();
            }
            if contains(row, &needle) {
                keep[index] = true;
                for &at in &ancestors {
                    keep[at] = true;
                }
            }
            ancestors.push(index);
        }
        (0..self.rows.len()).filter(|index| keep[*index]).collect()
    }

    /// The rows no collapsed ancestor hides.
    fn expanded(&self, collapsed: &HashSet<usize>) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.rows.len());
        let mut hidden_at: Option<usize> = None;
        for (index, row) in self.rows.iter().enumerate() {
            if let Some(depth) = hidden_at {
                if row.depth > depth {
                    continue;
                }
                hidden_at = None;
            }
            out.push(index);
            if row.expandable && collapsed.contains(&index) {
                hidden_at = Some(row.depth);
            }
        }
        out
    }

    /// The index of the row that holds `index`, if any.
    pub fn parent(&self, index: usize) -> Option<usize> {
        let depth = self.rows.get(index)?.depth;
        if depth == 0 {
            return None;
        }
        self.rows[..index].iter().rposition(|row| row.depth < depth)
    }

    /// The rows a structure or block row folds away.
    pub fn descendants(&self, index: usize) -> usize {
        let Some(row) = self.rows.get(index) else {
            return 0;
        };
        self.rows[index + 1..]
            .iter()
            .take_while(|other| other.depth > row.depth)
            .count()
    }
}

fn contains(row: &Row, needle: &str) -> bool {
    contains_text(&row.label, needle) || contains_text(&row.detail, needle)
}

/// Case-insensitive containment without a lowercased copy of every row, which
/// a 200,000-row document cannot afford per keystroke.
///
/// ASCII needles — every hash, name and type code the viewer shows — fold byte
/// wise. A needle with non-ASCII text falls back to full Unicode folding, so
/// the match is still the one the previous behaviour gave.
fn contains_text(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.is_ascii() {
        let haystack = text.as_bytes();
        let needle = needle.as_bytes();
        haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
    } else {
        text.to_lowercase().contains(needle)
    }
}

fn hash32(value: u32) -> String {
    format!("0x{value:08X}")
}

fn hash64(value: u64) -> String {
    format!("0x{value:016X}")
}

/// The name the catalog offers beside a hash, or nothing.
///
/// A unique candidate is shown as it is; an ambiguous hash says so, so nobody
/// reads the first spelling as the answer; a unique candidate says so too, so
/// an established name is never confused with a preimage that merely hashes
/// the same.
fn name_of(names: &Catalog, hash: u32) -> String {
    name_of_in(names, hash, None)
}

/// The name the catalog offers beside a hash in one native owner context.
fn name_of_in(names: &Catalog, hash: u32, context: Option<NameContext>) -> String {
    match names.resolve_in_context(hash, context) {
        Resolution::Unresolved => String::new(),
        Resolution::Unique(candidate) => format!("  \u{00B7}  {}", candidate.text),
        Resolution::Verified {
            candidate,
            alternatives,
        } => {
            if alternatives == 0 {
                format!("  \u{00B7}  {}", candidate.text)
            } else {
                let count = alternatives + 1;
                format!("  \u{00B7}  ambiguous ({count} candidates)")
            }
        }
        // Several texts reproduce the hash. Leading with one of them would
        // read as the answer, so the row says only that it is ambiguous.
        Resolution::Ambiguous(candidates) => {
            format!("  \u{00B7}  ambiguous ({} candidates)", candidates.len())
        }
    }
}

fn bytes_text(bytes: &[u8]) -> String {
    bytes_text_with(bytes, MAX_BYTES_SHOWN)
}

/// Every byte as hex, for the copy action.
fn bytes_full(bytes: &[u8]) -> String {
    bytes_text_with(bytes, usize::MAX)
}

fn bytes_text_with(bytes: &[u8], limit: usize) -> String {
    let shown: Vec<String> = bytes
        .iter()
        .take(limit)
        .map(|byte| format!("{byte:02X}"))
        .collect();
    let more = bytes.len().saturating_sub(limit);
    if more == 0 {
        shown.join(" ")
    } else {
        format!("{} … ({more} more)", shown.join(" "))
    }
}

/// The complete type word: the code, and the qualifier when it carries one.
fn type_word(code: u16, upper: u16) -> String {
    if upper == 0 {
        format!("0x{code:04X}")
    } else {
        format!("0x{code:04X} qualifier 0x{upper:04X}")
    }
}

fn scalar_text(scalar: &Scalar) -> String {
    match scalar {
        Scalar::Bool(inner) => inner.to_string(),
        Scalar::I8(inner) => inner.to_string(),
        Scalar::U8(inner) => inner.to_string(),
        Scalar::I16(inner) => inner.to_string(),
        Scalar::U16(inner) => inner.to_string(),
        Scalar::U32(inner) => inner.to_string(),
        Scalar::I32(inner) => inner.to_string(),
        Scalar::U64(inner) => inner.to_string(),
        Scalar::F16(inner) | Scalar::F32(inner) => format!("{inner}"),
        Scalar::Hash32(inner) => hash32(*inner),
        Scalar::Hash64(inner) => hash64(*inner),
        Scalar::Vector { values, count } => values[..usize::from(*count)]
            .iter()
            .map(|value| format!("{value}"))
            .collect::<Vec<String>>()
            .join(", "),
    }
}

fn reference_text(reference: &Reference) -> (String, Tone) {
    if reference.is_null() {
        return ("null".to_string(), Tone::Muted);
    }
    match reference.target {
        Some(target) => (
            format!(
                "block {} record {} {}",
                target.block,
                target.record,
                hash32(target.structure)
            ),
            Tone::Muted,
        ),
        None => (
            reference
                .fault
                .map_or_else(|| "unbound".to_string(), |fault| fault.text().to_string()),
            Tone::Warning,
        ),
    }
}

/// The detail text of one field value.
fn value_text_in(value: &Value, names: &Catalog, context: Option<NameContext>) -> (String, Tone) {
    value_text_with(value, names, MAX_BYTES_SHOWN, context)
}

/// The value text for the copy action: the row's reading, but every byte of a
/// value the row only samples.
fn value_copy_text_in(value: &Value, names: &Catalog, context: Option<NameContext>) -> String {
    value_text_with(value, names, usize::MAX, context).0
}

fn value_text_with(
    value: &Value,
    names: &Catalog,
    byte_limit: usize,
    context: Option<NameContext>,
) -> (String, Tone) {
    match value {
        Value::Scalar(scalar) => {
            let text = scalar_text(scalar);
            match scalar {
                Scalar::Hash32(inner) => {
                    // A stored value hash is not a schema identifier; the row
                    // reports what text, if any, reproduces it.
                    match names.resolve_in_context(*inner, context) {
                        Resolution::Unresolved => (format!("hash32 {text}"), Tone::Muted),
                        _ => (
                            format!("hash32 {text}{}", name_of_in(names, *inner, context)),
                            Tone::Accent,
                        ),
                    }
                }
                _ => (format!("{} {text}", scalar.type_name()), Tone::Normal),
            }
        }
        Value::Enum(inner) => {
            let named = inner
                .matches
                .iter()
                .map(|member| {
                    format!(
                        "{}{}",
                        hash32(member.name),
                        name_of_in(
                            names,
                            member.name,
                            Some(NameContext::enumeration(inner.enumeration))
                        )
                    )
                })
                .collect::<Vec<String>>()
                .join(", ");
            let text = format!("enum {} {}", hash32(inner.enumeration), inner.value);
            if named.is_empty() {
                let reason = if inner.defined {
                    "no member has this value"
                } else {
                    "the table defines no such enum"
                };
                (format!("{text}  \u{00B7}  {reason}"), Tone::Warning)
            } else {
                (format!("{text}  \u{00B7}  {named}"), Tone::Accent)
            }
        }
        Value::Structure(record) => (
            format!(
                "structure {}{}",
                hash32(record.structure),
                name_of_in(
                    names,
                    record.structure,
                    Some(NameContext::structure(record.structure))
                )
            ),
            Tone::Normal,
        ),
        Value::Reference(reference) => {
            let (text, tone) = reference_text(reference);
            (format!("reference \u{2192} {text}"), tone)
        }
        Value::Array(array) => {
            let head = format!("array[{}]", array.span.count);
            match &array.elements {
                Err(fault) => (format!("{head}  \u{00B7}  {fault}"), Tone::Warning),
                Ok(ArrayElements::Structure {
                    structure,
                    stride,
                    links,
                }) => (
                    format!(
                        "{head} of {stride} byte records {}{}  \u{00B7}  {} links",
                        hash32(*structure),
                        name_of(names, *structure),
                        links.len()
                    ),
                    Tone::Normal,
                ),
                Ok(ArrayElements::Reference { links }) => (
                    format!("{head} of references  \u{00B7}  {} bound", bound(links)),
                    Tone::Normal,
                ),
                Ok(ArrayElements::Hash32 { values }) => (
                    format!("{head} of hash32 {}", sample_hashes(values, names)),
                    Tone::Normal,
                ),
                Ok(ArrayElements::Enum32 {
                    enumeration,
                    values,
                }) => (
                    format!("{head} of enum {} values {values:?}", hash32(*enumeration)),
                    Tone::Normal,
                ),
                Ok(ArrayElements::Records { records }) => (
                    format!(
                        "{head} of inline records  \u{00B7}  {} records",
                        records.len()
                    ),
                    Tone::Normal,
                ),
                Ok(ArrayElements::Scalars { code, values }) => (
                    format!(
                        "{head} of type 0x{code:04X}  \u{00B7}  {} values",
                        values.len()
                    ),
                    Tone::Normal,
                ),
                Ok(ArrayElements::Kept { code, width, bytes }) => (
                    format!(
                        "{head} of 0x{code:04X} at {width} B  \u{00B7}  {} elements kept, value not established",
                        bytes.len() / (*width).max(1) as usize
                    ),
                    Tone::Warning,
                ),
                Ok(ArrayElements::Empty { word }) => (
                    format!(
                        "{head} and holds nothing  \u{00B7}  element type 0x{:04X}",
                        word & 0xffff
                    ),
                    Tone::Muted,
                ),
            }
        }
        Value::Map(map) => {
            let head = format!("map[{}]", map.span.count);
            match &map.entries {
                Err(fault) => (format!("{head}  \u{00B7}  {fault}"), Tone::Warning),
                Ok(entries) => {
                    let unavailable = if entries.unavailable == 0 {
                        String::new()
                    } else {
                        format!("  \u{00B7}  {} unavailable", entries.unavailable)
                    };
                    (
                        format!(
                            "{head} of entries {}{}  \u{00B7}  {} entries{unavailable}",
                            hash32(entries.structure),
                            name_of(names, entries.structure),
                            entries.links.len()
                        ),
                        if entries.unavailable == 0 {
                            Tone::Normal
                        } else {
                            Tone::Warning
                        },
                    )
                }
            }
        }
        Value::Bitset(bitset) => {
            let mut bits: Vec<String> = Vec::new();
            for (index, byte) in bitset.bytes.iter().enumerate() {
                for offset in 0..8 {
                    if byte & (1 << offset) != 0 {
                        bits.push((index * 8 + offset).to_string());
                    }
                }
            }
            let count = bitset.bit_count.map_or_else(
                || "unknown count".to_string(),
                |count| format!("{count} bits"),
            );
            let wide = if bitset.is_wide() {
                format!("  \u{00B7}  {} bytes kept", bitset.bytes.len())
            } else {
                String::new()
            };
            (
                format!(
                    "bitset {count}{wide}  \u{00B7}  set: {}",
                    if bits.is_empty() {
                        "none".to_string()
                    } else {
                        bits.join(", ")
                    }
                ),
                Tone::Normal,
            )
        }
        Value::Text(text) => match &text.text {
            Ok(value) => (format!("text \"{value}\""), Tone::Accent),
            Err(reason) => (format!("text unread  \u{00B7}  {reason}"), Tone::Warning),
        },
        Value::TextSlot { raw } => (
            format!("text slot  {}", bytes_text_with(raw, byte_limit)),
            Tone::Warning,
        ),
        Value::Descriptor { code, upper, .. } => (
            format!("element descriptor  \u{00B7}  type 0x{code:04X} upper {upper}"),
            Tone::Muted,
        ),
        Value::Unresolved {
            code,
            upper,
            category,
            raw,
            ..
        } => (
            format!(
                "type {} not read ({category})  \u{00B7}  {}",
                type_word(*code, *upper),
                bytes_text_with(raw, byte_limit)
            ),
            Tone::Warning,
        ),
        Value::Opaque {
            code,
            upper,
            width,
            raw,
            ..
        } => (
            format!(
                "type {} opaque, {width} B  \u{00B7}  {}",
                type_word(*code, *upper),
                bytes_text_with(raw, byte_limit)
            ),
            Tone::Warning,
        ),
    }
}

fn bound(links: &[Reference]) -> usize {
    links
        .iter()
        .filter(|reference| reference.target.is_some())
        .count()
}

fn sample_hashes(values: &[u32], names: &Catalog) -> String {
    if values.is_empty() {
        return "none".to_string();
    }
    let shown: Vec<String> = values
        .iter()
        .take(3)
        .map(|value| format!("{}{}", hash32(*value), name_of(names, *value)))
        .collect();
    if values.len() > 3 {
        format!("{} … ({} more)", shown.join(", "), values.len() - 3)
    } else {
        shown.join(", ")
    }
}

fn field_label(field: &Field, names: &Catalog, context: Option<NameContext>) -> String {
    let mut label = hash32(field.name);
    let name = name_of_in(names, field.name, context);
    if !name.is_empty() {
        label.push_str(&name);
    }
    label
}

struct Walker<'a> {
    names: &'a Catalog,
    rows: Vec<Row>,
    /// Document rows to walk past before the first kept row.
    skip: usize,
    /// Rows one page keeps.
    page: usize,
    /// Document rows visited so far.
    visited: usize,
    /// Whether a row after this page exists.
    more: bool,
}

impl<'a> Walker<'a> {
    fn with_page(names: &'a Catalog, skip: usize, page: usize) -> Self {
        Self {
            names,
            rows: Vec::new(),
            skip,
            page,
            visited: 0,
            more: false,
        }
    }

    fn push(&mut self, row: Row) -> bool {
        self.visited += 1;
        if self.visited <= self.skip {
            return true;
        }
        if self.rows.len() >= self.page {
            self.more = true;
            return false;
        }
        self.rows.push(row);
        true
    }

    /// Document rows this page covers; the next page starts here.
    fn loaded(&self) -> usize {
        self.skip + self.rows.len()
    }

    fn group(&mut self, depth: usize, label: String, detail: String, expandable: bool) {
        self.push(Row {
            depth,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable,
            tone: Tone::Normal,
        });
    }

    fn structure_rows(&mut self, structure: &lforge_rage9::psin::pso::Structure) {
        let context = NameContext::structure(structure.name);
        self.group(
            1,
            format!(
                "structure {}{}",
                hash32(structure.name),
                name_of_in(self.names, structure.name, Some(context))
            ),
            format!(
                "{} bytes, {} fields  \u{00B7}  signature {}, flags {}",
                structure.size,
                structure.fields.len(),
                hash32(structure.signature),
                hash32(structure.flags)
            ),
            !structure.fields.is_empty(),
        );
        for field in &structure.fields {
            let extent = structure
                .extent(field)
                .map_or_else(String::new, |extent| format!("{extent} B"));
            let label = if field.is_descriptor() {
                format!("element descriptor (field {})", hash32(field.name))
            } else {
                field_label(field, self.names, Some(context))
            };
            let detail = format!(
                "type 0x{:04X}  \u{00B7}  offset {}  \u{00B7}  {}  \u{00B7}  aux {}",
                field.code(),
                field.offset,
                if extent.is_empty() {
                    "no storage".to_string()
                } else {
                    extent
                },
                hash32(field.auxiliary)
            );
            let copy = format!("{label}  {detail}");
            self.push(Row {
                depth: 2,
                label,
                detail,
                copy,
                expandable: false,
                tone: Tone::Muted,
            });
        }
    }

    fn enum_rows(&mut self, enumeration: &lforge_rage9::psin::pso::Enumeration) {
        let context = NameContext::enumeration(enumeration.name);
        self.group(
            1,
            format!(
                "enum {}{}",
                hash32(enumeration.name),
                name_of_in(self.names, enumeration.name, Some(context))
            ),
            format!("{} values", enumeration.values.len()),
            !enumeration.values.is_empty(),
        );
        for member in &enumeration.values {
            let label = format!(
                "member {}{}",
                hash32(member.name),
                name_of_in(self.names, member.name, Some(context))
            );
            let detail = format!("value {}", member.value);
            self.push(Row {
                depth: 2,
                copy: format!("{label}  {detail}"),
                label,
                detail,
                expandable: false,
                tone: Tone::Muted,
            });
        }
    }

    fn block_rows(&mut self, block: &Block) {
        let (label, detail, expandable) = match &block.content {
            Content::Records {
                structure,
                stride,
                total,
                records,
            } => (
                format!("block {}  \u{00B7}  records", block.index),
                format!(
                    "type {}{}  \u{00B7}  {total} \u{00D7} {stride} B  \u{00B7}  {} decoded",
                    hash32(block.id),
                    name_of(self.names, *structure),
                    records.len()
                ),
                !records.is_empty(),
            ),
            Content::Pool {
                kind,
                total,
                entries,
            } => (
                format!("block {}  \u{00B7}  {}", block.index, kind.name()),
                format!("{total} elements  \u{00B7}  {} decoded", entries.len()),
                !entries.is_empty(),
            ),
            Content::Elements {
                code,
                width,
                total,
                entries,
            } => (
                format!("block {}  \u{00B7}  type 0x{code:04X}", block.index),
                format!(
                    "{total} \u{00D7} {width} B elements  \u{00B7}  {} decoded",
                    entries.len()
                ),
                !entries.is_empty(),
            ),
            Content::Unsupported { reason, .. } => (
                format!("block {}  \u{00B7}  unsupported", block.index),
                reason.clone(),
                false,
            ),
            Content::Words {
                code,
                width,
                total,
                bytes,
            } => (
                format!("block {}  \u{00B7}  type 0x{code:04X}", block.index),
                format!(
                    "{total} \u{00D7} {width} B elements  \u{00B7}  {} decoded  \u{00B7}  value not established",
                    bytes.len() / (*width).max(1) as usize
                ),
                !bytes.is_empty(),
            ),
            Content::ArrayHeaders {
                code,
                total,
                headers,
            } => (
                format!("block {}  \u{00B7}  array headers", block.index),
                format!(
                    "type 0x{code:04X}  \u{00B7}  {total} headers  \u{00B7}  {} decoded",
                    headers.len()
                ),
                !headers.is_empty(),
            ),
        };
        let tone = match &block.content {
            Content::Unsupported { .. } => Tone::Warning,
            _ => Tone::Normal,
        };
        self.push(Row {
            depth: 1,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable,
            tone,
        });
        self.content_rows(2, &block.content);
    }

    /// The rows of one block of a `0DRP` resource: the same contents a
    /// container block has, named by its segment and offset.
    fn resource_block_rows(&mut self, block: &lforge_rage9::odrp::Block) {
        let segment = match block.segment {
            lforge_rage9::resource::Segment::System => "system",
            lforge_rage9::resource::Segment::Graphics => "graphics",
        };
        let (kind, detail) = match &block.content {
            Content::Records {
                structure,
                stride,
                total,
                records,
            } => (
                "records",
                format!(
                    "{}{}  \u{00B7}  {total} \u{00D7} {stride} B  \u{00B7}  {} decoded",
                    hash32(block.id),
                    name_of(self.names, *structure),
                    records.len()
                ),
            ),
            Content::Pool {
                kind,
                total,
                entries,
            } => (
                kind.name(),
                format!("{total} elements  \u{00B7}  {} decoded", entries.len()),
            ),
            Content::Elements {
                code,
                width,
                total,
                entries,
            } => (
                "elements",
                format!(
                    "type 0x{code:04X}  \u{00B7}  {total} \u{00D7} {width} B  \u{00B7}  {} decoded",
                    entries.len()
                ),
            ),
            Content::Unsupported { reason, .. } => ("unsupported", reason.clone()),
            Content::Words {
                code,
                width,
                total,
                bytes,
            } => (
                "elements",
                format!(
                    "type 0x{code:04X}  \u{00B7}  {total} \u{00D7} {width} B  \u{00B7}  {} decoded  \u{00B7}  value not established",
                    bytes.len() / (*width).max(1) as usize
                ),
            ),
            Content::ArrayHeaders {
                code,
                total,
                headers,
            } => (
                "array headers",
                format!(
                    "type 0x{code:04X}  \u{00B7}  {total} headers  \u{00B7}  {} decoded",
                    headers.len()
                ),
            ),
        };
        let label = format!(
            "block {}  \u{00B7}  {segment} {:#x}  \u{00B7}  {kind}",
            block.index, block.offset
        );
        let tone = match &block.content {
            Content::Unsupported { .. } => Tone::Warning,
            _ => Tone::Normal,
        };
        let expandable = match &block.content {
            Content::Records { records, .. } => !records.is_empty(),
            Content::Pool { entries, .. } => !entries.is_empty(),
            Content::Elements { entries, .. } => !entries.is_empty(),
            Content::Words { bytes, .. } => !bytes.is_empty(),
            Content::ArrayHeaders { headers, .. } => !headers.is_empty(),
            Content::Unsupported { .. } => false,
        };
        self.push(Row {
            depth: 1,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable,
            tone,
        });
        self.content_rows(2, &block.content);
    }

    /// The rows under one block: its records, pool entries or elements.
    fn content_rows(&mut self, base: usize, content: &Content) {
        match content {
            Content::Records { records, .. } => {
                let shown: Vec<&Record> = records.iter().collect();
                for record in shown {
                    self.record_rows(base, record);
                }
            }
            Content::Pool { entries, .. } => {
                for (index, entry) in entries.iter().enumerate() {
                    let (text, tone, full) = match entry {
                        PoolEntry::Text(text) => (format!("\"{text}\""), Tone::Normal, None),
                        PoolEntry::Hash32(value) => (
                            format!("{}{}", hash32(*value), name_of(self.names, *value)),
                            if self.names.resolves(*value) {
                                Tone::Accent
                            } else {
                                Tone::Muted
                            },
                            None,
                        ),
                        PoolEntry::Reference(word) | PoolEntry::Word64(word) => {
                            (hash64(*word), Tone::Muted, None)
                        }
                        PoolEntry::Bytes(bytes) => {
                            (bytes_text(bytes), Tone::Warning, Some(bytes_full(bytes)))
                        }
                        PoolEntry::Word32(word) => (format!("0x{word:08X}"), Tone::Muted, None),
                        PoolEntry::Word128(bytes) => {
                            (bytes_text(bytes), Tone::Muted, Some(bytes_full(bytes)))
                        }
                    };
                    let copy = full.unwrap_or_else(|| text.clone());
                    self.push(Row {
                        depth: base,
                        label: format!("[{index}]"),
                        copy,
                        detail: text,
                        expandable: false,
                        tone,
                    });
                }
            }
            Content::Elements { entries, .. } => {
                for (index, entry) in entries.iter().enumerate() {
                    let text = format!("{} {}", entry.type_name(), scalar_text(entry));
                    self.push(Row {
                        depth: base,
                        label: format!("[{index}]"),
                        copy: text.clone(),
                        detail: text,
                        expandable: false,
                        tone: Tone::Muted,
                    });
                }
            }
            Content::Unsupported { .. } => {}
            Content::Words { width, bytes, .. } => {
                let width = (*width).max(1) as usize;
                for (index, chunk) in bytes.chunks_exact(width).enumerate() {
                    let text = bytes_text(chunk);
                    self.push(Row {
                        depth: base,
                        label: format!("[{index}]"),
                        copy: bytes_full(chunk),
                        detail: text,
                        expandable: false,
                        tone: Tone::Muted,
                    });
                }
            }
            Content::ArrayHeaders { headers, .. } => {
                for (index, header) in headers.iter().enumerate() {
                    let block = header.reference & 0xf_ffff;
                    let offset = header.reference >> 20;
                    let text = if header.reference == 0 {
                        format!(
                            "empty  \u{00B7}  count {} capacity {}",
                            header.count, header.capacity
                        )
                    } else {
                        format!(
                            "count {} capacity {}  \u{00B7}  block {block} + {offset:#x}",
                            header.count, header.capacity
                        )
                    };
                    self.push(Row {
                        depth: base,
                        label: format!("[{index}]"),
                        copy: text.clone(),
                        detail: text,
                        expandable: false,
                        tone: Tone::Muted,
                    });
                }
            }
        }
    }

    fn record_rows(&mut self, depth: usize, record: &Record) {
        let context = NameContext::structure(record.structure);
        let label = format!(
            "record {}  \u{00B7}  {}{}",
            record.offset,
            hash32(record.structure),
            name_of_in(self.names, record.structure, Some(context))
        );
        let detail = format!("{} fields", record.fields.len());
        self.push(Row {
            depth,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable: !record.fields.is_empty(),
            tone: Tone::Normal,
        });
        for field in &record.fields {
            self.value_rows(depth + 1, field, Some(context));
        }
    }

    fn value_rows(&mut self, depth: usize, field: &FieldValue, context: Option<NameContext>) {
        let label = if field.field.is_descriptor() {
            format!(
                "element descriptor  \u{00B7}  field {}",
                hash32(field.field.name)
            )
        } else {
            field_label(&field.field, self.names, context)
        };
        let (text, tone) = value_text_in(&field.value, self.names, context);
        // The detail shortens a sampled value; the clipboard does not.
        let copy = format!(
            "{label} = {}",
            value_copy_text_in(&field.value, self.names, context)
        );
        let expandable = self.has_children(&field.value);
        self.push(Row {
            depth,
            copy,
            label,
            detail: text,
            expandable,
            tone,
        });
        if !expandable {
            return;
        }
        match &field.value {
            Value::Structure(record) => {
                let context = Some(NameContext::structure(record.structure));
                for inner in &record.fields {
                    self.value_rows(depth + 1, inner, context);
                }
            }
            Value::Array(array) => match &array.elements {
                Err(_) => {}
                Ok(ArrayElements::Structure { links, .. }) => {
                    for link in links.iter() {
                        self.group(
                            depth + 1,
                            format!(
                                "[{index}] block {block}",
                                index = link.index,
                                block = link.target.block
                            ),
                            format!(
                                "record {} @{}  \u{00B7}  {}",
                                link.target.record,
                                link.target.offset,
                                hash32(link.target.structure)
                            ),
                            false,
                        );
                    }
                }
                Ok(ArrayElements::Reference { links }) => {
                    for (index, reference) in links.iter().enumerate() {
                        let (text, tone) = reference_text(reference);
                        self.push(Row {
                            depth: depth + 1,
                            label: format!("[{index}]"),
                            copy: text.clone(),
                            detail: text,
                            expandable: false,
                            tone,
                        });
                    }
                }
                Ok(ArrayElements::Hash32 { values }) => {
                    for (index, value) in values.iter().enumerate() {
                        self.push(Row {
                            depth: depth + 1,
                            label: format!("[{index}]"),
                            detail: format!("{}{}", hash32(*value), name_of(self.names, *value)),
                            copy: hash32(*value),
                            expandable: false,
                            tone: Tone::Muted,
                        });
                    }
                }
                Ok(ArrayElements::Enum32 { values, .. }) => {
                    for (index, value) in values.iter().enumerate() {
                        self.push(Row {
                            depth: depth + 1,
                            label: format!("[{index}]"),
                            detail: value.to_string(),
                            copy: value.to_string(),
                            expandable: false,
                            tone: Tone::Muted,
                        });
                    }
                }
                Ok(ArrayElements::Records { records }) => {
                    for record in records.iter() {
                        self.record_rows(depth + 1, record);
                    }
                }
                Ok(ArrayElements::Scalars { values, .. }) => {
                    for (index, value) in values.iter().enumerate() {
                        let text = format!("{} {}", value.type_name(), scalar_text(value));
                        self.push(Row {
                            depth: depth + 1,
                            label: format!("[{index}]"),
                            detail: text.clone(),
                            copy: text,
                            expandable: false,
                            tone: Tone::Muted,
                        });
                    }
                }
                Ok(ArrayElements::Empty { .. }) => {}
                Ok(ArrayElements::Kept { width, bytes, .. }) => {
                    let width = (*width).max(1) as usize;
                    for (index, chunk) in bytes.chunks_exact(width).enumerate() {
                        let text = bytes_text(chunk);
                        self.push(Row {
                            depth: depth + 1,
                            label: format!("[{index}]"),
                            copy: bytes_full(chunk),
                            detail: text,
                            expandable: false,
                            tone: Tone::Muted,
                        });
                    }
                }
            },
            Value::Map(map) => {
                if let Ok(entries) = &map.entries {
                    for (index, link) in entries.links.iter().enumerate() {
                        // A map entry is the link, not the structure it points
                        // at: the target block and record are what identifies
                        // it, so the detail and the copy both carry them.
                        let text = format!(
                            "block {} record {} of {}{} at offset {}",
                            link.target.block,
                            link.target.record,
                            hash32(link.target.structure),
                            name_of(self.names, link.target.structure),
                            link.target.offset
                        );
                        self.push(Row {
                            depth: depth + 1,
                            label: format!("[{index}]"),
                            detail: text.clone(),
                            copy: format!("[{index}]  {text}"),
                            expandable: false,
                            tone: Tone::Muted,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    fn has_children(&self, value: &Value) -> bool {
        match value {
            Value::Structure(record) => !record.fields.is_empty(),
            Value::Array(array) => match &array.elements {
                Ok(ArrayElements::Structure { links, .. }) => !links.is_empty(),
                Ok(ArrayElements::Reference { links }) => !links.is_empty(),
                Ok(ArrayElements::Hash32 { values }) => !values.is_empty(),
                Ok(ArrayElements::Enum32 { values, .. }) => !values.is_empty(),
                Ok(ArrayElements::Records { records }) => !records.is_empty(),
                Ok(ArrayElements::Scalars { values, .. }) => !values.is_empty(),
                Ok(ArrayElements::Kept { bytes, .. }) => !bytes.is_empty(),
                Ok(ArrayElements::Empty { .. }) => false,
                Err(_) => false,
            },
            Value::Map(map) => map
                .entries
                .as_ref()
                .is_ok_and(|entries| !entries.links.is_empty()),
            _ => false,
        }
    }
}

/// Builds the rows of one decoded document.
#[cfg(test)]
pub fn build(document: &Document, names: &Catalog) -> Tree {
    build_page(document, names, 0)
}

/// The rows of the page starting at document row `skip`, whichever encoding the
/// container was decoded from.
pub fn page_of(document: &lforge_core::metadata::Document, names: &Catalog, skip: usize) -> Tree {
    match document {
        lforge_core::metadata::Document::Pso(document) => build_page(document, names, skip),
        lforge_core::metadata::Document::Pmap(document) => build_pmap_page(document, names, skip),
        lforge_core::metadata::Document::Rbf0(document) => build_rbf0_page(document, skip),
        lforge_core::metadata::Document::Odrp(document) => build_odrp_page(document, names, skip),
    }
}

/// [`build`] starting at document row `skip`, so a document larger than one
/// page stays reachable page by page.
pub fn build_page(document: &Document, names: &Catalog, skip: usize) -> Tree {
    build_page_with(document, names, skip, PAGE_ROWS)
}

/// [`page_of`] with an explicit page size, so a scan and a filtered view can
/// walk a document without materializing a production-sized page at a time.
fn page_of_with(
    document: &lforge_core::metadata::Document,
    names: &Catalog,
    skip: usize,
    page: usize,
) -> Tree {
    match document {
        lforge_core::metadata::Document::Pso(document) => {
            build_page_with(document, names, skip, page)
        }
        lforge_core::metadata::Document::Pmap(document) => {
            build_pmap_page_with(document, names, skip, page)
        }
        lforge_core::metadata::Document::Rbf0(document) => {
            build_rbf0_page_with(document, skip, page)
        }
        lforge_core::metadata::Document::Odrp(document) => {
            build_odrp_page_with(document, names, skip, page)
        }
    }
}

/// One bit per document row: the rows a filter keeps, which are the rows whose
/// text matches and the ancestors that hold them.
///
/// A bit per row is what lets the whole document be searched while only one
/// page of rows is ever materialized: a million-row document needs 128 KiB.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Kept {
    words: Vec<u64>,
    /// How many document rows the walk decided, which is the rows scanned.
    rows: usize,
}

impl Kept {
    /// A kept set over `rows` document rows with `marks` kept, so a filter's
    /// result can be built without scanning a document.
    #[cfg(test)]
    pub fn from_marks(marks: &[usize], rows: usize) -> Self {
        let mut kept = Self::default();
        for &mark in marks {
            kept.mark(mark);
        }
        kept.rows = rows;
        kept
    }

    /// Marks document row `index` as kept.
    fn mark(&mut self, index: usize) {
        let word = index / 64;
        if self.words.len() <= word {
            self.words.resize(word + 1, 0);
        }
        self.words[word] |= 1 << (index % 64);
    }

    /// Whether document row `index` is kept.
    pub fn contains(&self, index: usize) -> bool {
        self.words
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }

    /// The document rows the walk decided.
    pub fn scanned(&self) -> usize {
        self.rows
    }

    /// The rows the filter keeps, matches and the ancestors that hold them.
    pub fn count(&self) -> usize {
        self.words
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }
}

/// Walks every page of `document` and keeps the rows that match `needle`
/// together with the ancestors that hold them.
///
/// `None` means the scan was cancelled. One page of rows is materialized at a
/// time and dropped before the next, so a document of any size is searched
/// inside a page of memory.
pub fn scan(
    document: &lforge_core::metadata::Document,
    names: &Catalog,
    needle: &str,
    cancel: &AtomicBool,
) -> Option<Kept> {
    let needle = needle.trim().to_lowercase();
    let mut kept = Kept::default();
    // The open ancestors of the row being read, by document row and depth. The
    // stack carries across pages because the walk is in document order.
    let mut ancestors: Vec<(usize, usize)> = Vec::new();
    let mut skip = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let page = page_of_with(document, names, skip, SCAN_PAGE);
        for row in &page.rows {
            while ancestors
                .last()
                .is_some_and(|&(_, depth)| depth >= row.depth)
            {
                ancestors.pop();
            }
            let index = kept.rows;
            if contains(row, &needle) {
                kept.mark(index);
                for &(ancestor, _) in &ancestors {
                    kept.mark(ancestor);
                }
            }
            ancestors.push((index, row.depth));
            kept.rows += 1;
        }
        if !page.has_more || page.rows.is_empty() {
            return Some(kept);
        }
        skip = page.loaded;
    }
}

/// The rows of a filtered view: the kept rows from `skip` on, at most `page` of
/// them, with the hierarchy that holds them.
///
/// The document is walked page by page, so a filtered page costs one page of
/// the document and the rows it keeps, never the whole document.
pub fn filtered_page(
    document: &lforge_core::metadata::Document,
    names: &Catalog,
    kept: &Kept,
    skip: usize,
    page: usize,
) -> Tree {
    let mut rows = Vec::new();
    let mut has_more = false;
    let mut seen = 0usize;
    let mut index = 0usize;
    let mut document_skip = 0usize;
    // Every page of a document carries the same document-wide status, summary
    // and notes, so the first one is the whole answer.
    let mut status = "decoded";
    let mut summary = String::new();
    let mut issues: Vec<String> = Vec::new();
    let mut first = true;
    'walk: loop {
        let document_page = page_of_with(document, names, document_skip, SCAN_PAGE);
        if first {
            status = document_page.status;
            summary = document_page.summary.clone();
            issues = document_page.issues.clone();
            first = false;
        }
        let walked = document_page.rows.len();
        for row in document_page.rows {
            if kept.contains(index) {
                if seen >= skip {
                    if rows.len() >= page {
                        has_more = true;
                        break 'walk;
                    }
                    rows.push(row);
                }
                seen += 1;
            }
            index += 1;
        }
        if !document_page.has_more || walked == 0 {
            break;
        }
        document_skip = document_page.loaded;
    }
    Tree {
        loaded: skip + rows.len(),
        rows,
        status,
        summary,
        issues,
        has_more,
    }
}

fn build_page_with(document: &Document, names: &Catalog, skip: usize, page: usize) -> Tree {
    let records = document.record_count();
    let mut walker = Walker::with_page(names, skip, page);
    walker.group(
        0,
        "schema".to_string(),
        format!(
            "{} structures, {} enums",
            document.structures.len(),
            document.enums.len()
        ),
        !document.structures.is_empty() || !document.enums.is_empty(),
    );
    for structure in &document.structures {
        walker.structure_rows(structure);
    }
    for enumeration in &document.enums {
        walker.enum_rows(enumeration);
    }
    walker.group(
        0,
        "instances".to_string(),
        format!(
            "{} blocks, {records} records decoded",
            document.blocks.len()
        ),
        !document.blocks.is_empty(),
    );
    for block in &document.blocks {
        walker.block_rows(block);
    }
    let issues = document.issues.clone();
    if !issues.is_empty() {
        walker.group(
            0,
            "issues".to_string(),
            format!("{} reported", issues.len()),
            true,
        );
        for issue in &issues {
            walker.push(Row {
                depth: 1,
                label: issue.clone(),
                detail: String::new(),
                copy: issue.clone(),
                expandable: false,
                tone: Tone::Warning,
            });
        }
    }
    // The document states its own status; the tree adds no second opinion.
    let status = document.status();
    let summary = match document.header {
        Some(header) => format!(
            "{} structures  \u{00B7}  {} blocks  \u{00B7}  {} records  \u{00B7}  {} roots",
            document.structures.len(),
            document.blocks.len(),
            records,
            header.roots
        ),
        None => format!(
            "{} structures  \u{00B7}  {} blocks  \u{00B7}  {} records",
            document.structures.len(),
            document.blocks.len(),
            records
        ),
    };
    let has_more = walker.more;
    let loaded = walker.loaded();
    Tree {
        rows: walker.rows,
        status,
        summary,
        issues,
        has_more,
        loaded,
    }
}

/// Builds the rows of one decoded `0DRP` metadata resource.
#[cfg(test)]
///
/// The rows show what the resource stores: its header, the schema, every block
/// with its segment and offset, the root blocks no reference reaches, and the
/// decoder's notes. A block expands to its records; a record expands to its
/// fields; a text value shows the string its reference names.
pub fn build_odrp(document: &lforge_rage9::odrp::Document, names: &Catalog) -> Tree {
    build_odrp_page(document, names, 0)
}

/// [`build_odrp`] starting at document row `skip`.
pub fn build_odrp_page(
    document: &lforge_rage9::odrp::Document,
    names: &Catalog,
    skip: usize,
) -> Tree {
    build_odrp_page_with(document, names, skip, PAGE_ROWS)
}

fn build_odrp_page_with(
    document: &lforge_rage9::odrp::Document,
    names: &Catalog,
    skip: usize,
    page: usize,
) -> Tree {
    let mut walker = Walker::with_page(names, skip, page);
    let header = document.header;
    walker.group(
        0,
        "header".to_string(),
        format!(
            "object type 0x{:02X}  \u{00B7}  {} system and {} graphics pages",
            header.object_type, header.system_pages, header.graphics_pages
        ),
        true,
    );
    for (label, detail) in [
        (
            "root block".to_string(),
            format!(
                "{} at +0x20  \u{00B7}  {} root blocks derived from the references",
                header.root_block,
                document.roots.len()
            ),
        ),
        (
            "counts".to_string(),
            format!(
                "{} structures  \u{00B7}  {} enums  \u{00B7}  {} blocks",
                header.structures, header.enums, header.blocks
            ),
        ),
        (
            "page map".to_string(),
            format!(
                "system offset {:#x}  \u{00B7}  {} system and {} graphics pages",
                header.page_map, header.system_pages, header.graphics_pages
            ),
        ),
        (
            "unknown word".to_string(),
            format!(
                "{} at +0x4E  \u{00B7}  extra pointer {}",
                header.unknown,
                header
                    .extra_pointer
                    .map_or_else(|| "none".to_string(), |pointer| format!("{pointer:#x}"))
            ),
        ),
    ] {
        walker.push(Row {
            depth: 1,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable: false,
            tone: Tone::Muted,
        });
    }
    walker.group(
        0,
        "schema".to_string(),
        format!(
            "{} structures, {} enums",
            document.structures.len(),
            document.enums.len()
        ),
        !document.structures.is_empty() || !document.enums.is_empty(),
    );
    for structure in &document.structures {
        walker.structure_rows(structure);
    }
    for enumeration in &document.enums {
        walker.enum_rows(enumeration);
    }
    let records = document.record_count();
    walker.group(
        0,
        "blocks".to_string(),
        format!(
            "{} blocks, {records} records decoded",
            document.blocks.len()
        ),
        !document.blocks.is_empty(),
    );
    for block in &document.blocks {
        walker.resource_block_rows(block);
    }
    walker.group(
        0,
        "roots".to_string(),
        format!("{} blocks no reference reaches", document.roots.len()),
        !document.roots.is_empty(),
    );
    for number in &document.roots {
        let Some(block) = document.blocks.iter().find(|block| block.index == *number) else {
            continue;
        };
        let label = format!(
            "block {}  \u{00B7}  {}{}",
            block.index,
            hash32(block.id),
            name_of(names, block.id)
        );
        let detail = format!(
            "{} segment at {:#x}  \u{00B7}  {} bytes",
            match block.segment {
                lforge_rage9::resource::Segment::System => "system",
                lforge_rage9::resource::Segment::Graphics => "graphics",
            },
            block.offset,
            block.len
        );
        walker.push(Row {
            depth: 1,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable: false,
            tone: Tone::Normal,
        });
    }
    let issues = document.issues.clone();
    if !issues.is_empty() {
        walker.group(
            0,
            "issues".to_string(),
            format!("{} reported", issues.len()),
            true,
        );
        for issue in &issues {
            walker.push(Row {
                depth: 1,
                label: issue.clone(),
                detail: String::new(),
                copy: issue.clone(),
                expandable: false,
                tone: Tone::Warning,
            });
        }
    }
    let summary = format!(
        "{} structures  \u{00B7}  {} blocks  \u{00B7}  {records} records  \u{00B7}  {} texts  \u{00B7}  depth {}",
        document.structures.len(),
        document.blocks.len(),
        document.text_count(),
        document.depth()
    );
    let has_more = walker.more;
    let loaded = walker.loaded();
    Tree {
        rows: walker.rows,
        status: document.status(),
        summary,
        issues,
        // A cut decode reports itself in `status`, so `has_more` is about rows
        // this page did not reach.
        has_more,
        loaded,
    }
}

/// The most characters of one text value a row shows.
const MAX_RBF0_TEXT: usize = 160;

/// Builds the rows of one decoded `RBF0` document.
#[cfg(test)]
///
/// The rows follow the document: the root element, then its attributes, then
/// its body in the order the payload stores it. Repeated sibling elements are
/// the document's own way of writing a list, so they are kept as they are
/// rather than folded into an array the payload does not have.
pub fn build_rbf0(document: &rbf::Document) -> Tree {
    build_rbf0_page(document, 0)
}

/// [`build_rbf0`] starting at document row `skip`.
pub fn build_rbf0_page(document: &rbf::Document, skip: usize) -> Tree {
    build_rbf0_page_with(document, skip, PAGE_ROWS)
}

fn build_rbf0_page_with(document: &rbf::Document, skip: usize, page: usize) -> Tree {
    let mut walker = Rbf0Walker {
        document,
        rows: Vec::new(),
        skip,
        page,
        visited: 0,
        more: false,
    };
    walker.group(
        0,
        "document".to_string(),
        format!(
            "{}  \u{00B7}  {} names  \u{00B7}  depth {}  \u{00B7}  {}",
            if document.header.versioned {
                format!("versioned, number width {}", document.header.number_len())
            } else {
                format!("versionless, number width {}", document.header.number_len())
            },
            document.names.len(),
            document.depth(),
            document.status()
        ),
    );
    walker.element_rows(1, &document.root);
    let base = 1;
    if !document.names.is_empty() {
        walker.group(
            base,
            "name table".to_string(),
            format!("{} defined", document.names.len()),
        );
        for (index, name) in document.names.iter().enumerate() {
            // A name is payload text: one that is not UTF-8 has no characters
            // to show, and saying so is not the same as showing "".
            let shown = name
                .clone()
                .unwrap_or_else(|| "(not valid UTF-8)".to_string());
            walker.push(Row {
                depth: base + 1,
                label: format!("[{index}] {shown}"),
                detail: String::new(),
                copy: name.clone().unwrap_or_default(),
                expandable: false,
                tone: Tone::Muted,
            });
            if walker.more {
                break;
            }
        }
    }
    if !document.diagnostics.is_empty() {
        walker.group(
            base,
            "notes".to_string(),
            format!("{} reported", document.diagnostics.len()),
        );
        for diagnostic in &document.diagnostics {
            walker.push(Row {
                depth: base + 1,
                label: diagnostic.message.to_string(),
                detail: format!("offset {}", diagnostic.offset),
                copy: format!("{} @{}", diagnostic.message, diagnostic.offset),
                expandable: false,
                tone: Tone::Warning,
            });
            if walker.more {
                break;
            }
        }
    }
    let mut issues: Vec<String> = document
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.to_string())
        .collect();
    if let Some(failure) = &document.failure {
        issues.push(failure.to_string());
        walker.push(Row {
            depth: 1,
            label: format!("the parse stopped: {:?}", failure.kind),
            detail: failure.to_string(),
            copy: failure.to_string(),
            expandable: false,
            tone: Tone::Warning,
        });
    }
    if document.trailing != 0 {
        let note = format!("{} bytes follow the root element", document.trailing);
        issues.push(note.clone());
        walker.push(Row {
            depth: 1,
            label: note.clone(),
            detail: String::new(),
            copy: note,
            expandable: false,
            tone: Tone::Warning,
        });
    }
    let has_more = walker.more;
    let loaded = walker.loaded();
    Tree {
        rows: walker.rows,
        status: document.status(),
        summary: format!(
            "{} elements  \u{00B7}  {} names  \u{00B7}  depth {}",
            document.elements(),
            document.names.len(),
            document.depth()
        ),
        issues,
        has_more,
        loaded,
    }
}

struct Rbf0Walker<'a> {
    document: &'a rbf::Document,
    rows: Vec<Row>,
    skip: usize,
    page: usize,
    visited: usize,
    more: bool,
}

impl<'a> Rbf0Walker<'a> {
    fn push(&mut self, row: Row) -> bool {
        self.visited += 1;
        if self.visited <= self.skip {
            return true;
        }
        if self.rows.len() >= self.page {
            self.more = true;
            return false;
        }
        self.rows.push(row);
        true
    }

    fn loaded(&self) -> usize {
        self.skip + self.rows.len()
    }

    fn group(&mut self, depth: usize, label: String, detail: String) {
        self.push(Row {
            depth,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable: false,
            tone: Tone::Normal,
        });
    }

    fn name(&self, index: u16) -> String {
        match self.document.name(index) {
            Some(name) => name.to_string(),
            None => format!("#{index}"),
        }
    }

    fn element_rows(&mut self, depth: usize, element: &rbf::Element) {
        let label = self.name(element.index);
        let detail = format!(
            "{} attributes  \u{00B7}  {} children  \u{00B7}  offset {}..{}",
            element.attributes.len(),
            element.children.len(),
            element.offset,
            element.end
        );
        let expandable = !element.attributes.is_empty() || !element.children.is_empty();
        if !self.push(Row {
            depth,
            copy: format!("<{label}>  {detail}"),
            label,
            detail,
            expandable,
            tone: Tone::Accent,
        }) {
            return;
        }
        if !expandable {
            return;
        }
        let mut shown = 0usize;
        for attribute in &element.attributes {
            shown += 1;
            let name = self.name(attribute.index);
            let (detail, tone) = self.value_text(&attribute.value);
            let copy = self.copy_text(&attribute.value, &detail);
            if !self.push(Row {
                depth: depth + 1,
                label: format!("@{name}"),
                copy: format!("@{name} = {copy}"),
                detail,
                expandable: false,
                tone,
            }) {
                return;
            }
        }
        for node in &element.children {
            shown += 1;
            match node {
                rbf::Node::Element(child) => self.element_rows(depth + 1, child),
                rbf::Node::Field(field) => {
                    let name = self.name(field.index);
                    let (detail, tone) = self.value_text(&field.value);
                    let copy = self.copy_text(&field.value, &detail);
                    if !self.push(Row {
                        depth: depth + 1,
                        label: name.clone(),
                        copy: format!("{name} = {copy}"),
                        detail,
                        expandable: false,
                        tone,
                    }) {
                        return;
                    }
                }
                rbf::Node::Text(text) => {
                    let (detail, tone, copy) = match text.text() {
                        Some((value, _)) => {
                            let mut shown: String = value.chars().take(MAX_RBF0_TEXT).collect();
                            if value.chars().count() > MAX_RBF0_TEXT {
                                shown.push('…');
                            }
                            (shown, Tone::Normal, value.to_string())
                        }
                        // Bytes the read budget dropped are not the same as
                        // bytes that are not text.
                        None if text.bytes.len() < text.declared => {
                            let detail = format!("{} bytes, not kept", text.declared);
                            (detail.clone(), Tone::Warning, detail)
                        }
                        None => {
                            let detail = format!("{} bytes, not text", text.declared);
                            (detail.clone(), Tone::Warning, detail)
                        }
                    };
                    if !self.push(Row {
                        depth: depth + 1,
                        label: "text".to_string(),
                        copy,
                        detail,
                        expandable: false,
                        tone,
                    }) {
                        return;
                    }
                }
            }
            if self.more {
                return;
            }
        }
        if element.children.len() + element.attributes.len() > shown {
            self.group(
                depth + 1,
                format!(
                    "… {} more rows",
                    element.children.len() + element.attributes.len() - shown
                ),
                String::new(),
            );
        }
    }

    /// The detail text of one value, with the reading its class establishes.
    fn value_text(&self, value: &rbf::Value) -> (String, Tone) {
        match value {
            rbf::Value::Bytes { declared, .. } => match value.text() {
                Some((text, _)) => {
                    let mut shown: String = text.chars().take(MAX_RBF0_TEXT).collect();
                    if text.chars().count() > MAX_RBF0_TEXT {
                        shown.push('…');
                    }
                    (shown, Tone::Accent)
                }
                // Bytes the read budget dropped are not the same as bytes that
                // are not text.
                None if value.bytes().len() < *declared => {
                    (format!("{declared} bytes, not kept"), Tone::Warning)
                }
                None => (
                    format!(
                        "{declared} bytes, not text  \u{00B7}  {}",
                        bytes_text(value.bytes())
                    ),
                    Tone::Warning,
                ),
            },
            rbf::Value::Number { code: 1, .. } => match value.integer() {
                Some(integer) => (format!("{integer}  \u{00B7}  integer"), Tone::Normal),
                None => (bytes_text(value.bytes()), Tone::Muted),
            },
            rbf::Value::Number { code: 4, .. } => match value.float() {
                Some(float) => (format!("{float}  \u{00B7}  double"), Tone::Normal),
                None => (bytes_text(value.bytes()), Tone::Muted),
            },
            rbf::Value::Number { .. } => (bytes_text(value.bytes()), Tone::Muted),
            rbf::Value::Zero { code } => (
                format!("no value bytes  \u{00B7}  class {code}  \u{00B7}  meaning unknown"),
                Tone::Muted,
            ),
            rbf::Value::Fixed { bytes, .. } => (bytes_text(bytes), Tone::Warning),
        }
    }

    /// The whole text a value establishes, for the copy action. The detail
    /// line shortens a long value; the clipboard must not.
    fn copy_text(&self, value: &rbf::Value, detail: &str) -> String {
        match value.text() {
            Some((text, _)) => text.to_string(),
            // Bytes that are not text are still the value: copy all of them.
            None => match value {
                rbf::Value::Bytes {
                    bytes, declared, ..
                } if bytes.len() == *declared => format!(
                    "{declared} bytes, not text  \u{00B7}  {}",
                    bytes_full(bytes)
                ),
                _ => detail.to_string(),
            },
        }
    }
}

/// Builds the rows of one decoded `PMAP` metadata container.
#[cfg(test)]
///
/// A `PMAP` document is not an `LSCH` one: its schema is a list of structures
/// and enumerations keyed by a 32-bit type id, and its instance blocks hold
/// records of the declared size. The rows keep the identities the document
/// stores — type ids and field-name hashes stay hashes, with a candidate added
/// beside them — and show, for every field, the extent the schema implies and
/// the value the decoder established, or the exact bytes it kept instead.
pub fn build_pmap(document: &pmap::Document, names: &Catalog) -> Tree {
    build_pmap_page(document, names, 0)
}

/// [`build_pmap`] starting at document row `skip`.
pub fn build_pmap_page(document: &pmap::Document, names: &Catalog, skip: usize) -> Tree {
    build_pmap_page_with(document, names, skip, PAGE_ROWS)
}

fn build_pmap_page_with(
    document: &pmap::Document,
    names: &Catalog,
    skip: usize,
    page: usize,
) -> Tree {
    let mut walker = Walker::with_page(names, skip, page);
    walker.group(
        0,
        "schema".to_string(),
        format!(
            "{} types  \u{00B7}  {} structures, {} enums",
            document.types.len(),
            document.structure_count(),
            document.enumeration_count()
        ),
        !document.types.is_empty(),
    );
    for entry in &document.types {
        match &entry.definition {
            pmap::Definition::Structure(structure) => {
                walker.pmap_structure_rows(entry, structure);
            }
            pmap::Definition::Enumeration(enumeration) => {
                walker.pmap_enumeration_rows(entry, enumeration);
            }
        }
    }

    let records = document.stored_record_count();
    walker.group(
        0,
        "instances".to_string(),
        format!(
            "{} blocks, {records} records decoded",
            document.blocks.len()
        ),
        !document.blocks.is_empty(),
    );
    for block in &document.blocks {
        walker.pmap_block_rows(block);
    }

    if !document.identifiers.is_empty() {
        let tables: usize = document
            .identifiers
            .iter()
            .map(|identifiers| identifiers.tables.len())
            .sum();
        let entries: usize = document
            .identifiers
            .iter()
            .flat_map(|identifiers| identifiers.tables.iter())
            .map(|table| table.entries.len())
            .sum();
        walker.group(
            0,
            "identifiers".to_string(),
            format!(
                "{} sections, {tables} tables, {entries} entries",
                document.identifiers.len()
            ),
            true,
        );
        for identifiers in &document.identifiers {
            walker.pmap_identifier_rows(identifiers);
        }
    }

    let issues = document.issues.clone();
    if !issues.is_empty() {
        walker.group(
            0,
            "issues".to_string(),
            format!("{} reported", issues.len()),
            true,
        );
        for issue in &issues {
            walker.push(Row {
                depth: 1,
                label: issue.clone(),
                detail: String::new(),
                copy: issue.clone(),
                expandable: false,
                tone: Tone::Warning,
            });
        }
    }
    // The document states its own status; the tree adds no second opinion.
    let status = document.status();
    let summary = format!(
        "{} types  \u{00B7}  {} instance blocks  \u{00B7}  {records} records",
        document.types.len(),
        document.instance_blocks()
    );
    let has_more = walker.more;
    let loaded = walker.loaded();
    Tree {
        rows: walker.rows,
        status,
        summary,
        issues,
        has_more,
        loaded,
    }
}

/// The label of one `PMAP` field: the stored hash and any candidate beside it.
fn pmap_field_label(field: &pmap::Field, names: &Catalog) -> String {
    if field.is_descriptor() {
        return format!("element descriptor  \u{00B7}  field {}", hash32(field.name));
    }
    format!("{}{}", hash32(field.name), name_of(names, field.name))
}

/// The text of one `PMAP` value, with the reading its kind establishes.
fn pmap_value_text(value: &pmap::Value, names: &Catalog) -> (String, Tone) {
    pmap_value_text_with(value, names, MAX_BYTES_SHOWN)
}

/// The `PMAP` value text for the copy action: every byte of a sampled value.
fn pmap_value_copy_text(value: &pmap::Value, names: &Catalog) -> String {
    pmap_value_text_with(value, names, usize::MAX).0
}

fn pmap_value_text_with(value: &pmap::Value, names: &Catalog, byte_limit: usize) -> (String, Tone) {
    match value {
        pmap::Value::Bool(flag) => (flag.to_string(), Tone::Normal),
        pmap::Value::Hash32(hash) => (
            format!("{}{}", hash32(*hash), name_of(names, *hash)),
            if names.resolves(*hash) {
                Tone::Accent
            } else {
                Tone::Muted
            },
        ),
        pmap::Value::Text(text) => (format!("\"{text}\""), Tone::Normal),
        pmap::Value::Name {
            block,
            offset,
            text,
            ..
        } => match text {
            Ok(text) => (
                format!("\"{text}\"  \u{00B7}  block {block} + {offset:#x}"),
                Tone::Accent,
            ),
            Err(fault) => (
                format!("unresolved name reference  \u{00B7}  {}", fault.text()),
                Tone::Warning,
            ),
        },
        pmap::Value::Empty => ("no storage".to_string(), Tone::Muted),
        pmap::Value::Opaque { width, bytes } => (
            format!(
                "{width} B  \u{00B7}  {}  \u{00B7}  value not established",
                bytes_text_with(bytes, byte_limit)
            ),
            Tone::Muted,
        ),
        pmap::Value::Partial { width, bytes } => (
            format!(
                "{width} B  \u{00B7}  {}  \u{00B7}  the record ends before the field",
                bytes_text_with(bytes, byte_limit)
            ),
            Tone::Warning,
        ),
    }
}

impl Walker<'_> {
    fn pmap_structure_rows(&mut self, entry: &pmap::TypeEntry, structure: &pmap::Structure) {
        self.group(
            1,
            format!(
                "structure {}{}",
                hash32(entry.id),
                name_of(self.names, entry.id)
            ),
            format!(
                "{} bytes, {} fields  \u{00B7}  signature {}  \u{00B7}  subtype {}",
                structure.size,
                structure.fields.len(),
                hash32(entry.signature),
                structure.subtype
            ),
            !structure.fields.is_empty(),
        );
        for field in &structure.fields {
            let label = pmap_field_label(field, self.names);
            let extent = structure
                .extent(field)
                .map_or_else(|| "no storage".to_string(), |extent| format!("{extent} B"));
            let detail = format!(
                "kind 0x{:02X}  \u{00B7}  qualifier {}  \u{00B7}  offset {}  \u{00B7}  {extent}",
                field.kind, field.qualifier, field.offset
            );
            self.push(Row {
                depth: 2,
                copy: format!("{label}  {detail}"),
                label,
                detail,
                expandable: false,
                tone: Tone::Muted,
            });
        }
    }

    fn pmap_enumeration_rows(&mut self, entry: &pmap::TypeEntry, enumeration: &pmap::Enumeration) {
        self.group(
            1,
            format!("enum {}{}", hash32(entry.id), name_of(self.names, entry.id)),
            format!(
                "{} members  \u{00B7}  signature {}  \u{00B7}  subtype {}",
                enumeration.members.len(),
                hash32(entry.signature),
                enumeration.subtype
            ),
            !enumeration.members.is_empty(),
        );
        for member in &enumeration.members {
            let label = format!(
                "member {}{}",
                hash32(member.name),
                name_of(self.names, member.name)
            );
            let detail = format!("value {}", member.value);
            self.push(Row {
                depth: 2,
                copy: format!("{label}  {detail}"),
                label,
                detail,
                expandable: false,
                tone: Tone::Muted,
            });
        }
    }

    fn pmap_block_rows(&mut self, block: &pmap::BlockContent) {
        let (label, detail, expandable, tone) = match &block.content {
            pmap::Content::Instances {
                structure,
                size,
                total,
                records,
            } => (
                format!("block {}  \u{00B7}  records", block.block.index),
                format!(
                    "type {}{}  \u{00B7}  {total} \u{00D7} {size} B  \u{00B7}  {} decoded",
                    hash32(*structure),
                    name_of(self.names, *structure),
                    records.len()
                ),
                !records.is_empty(),
                Tone::Normal,
            ),
            pmap::Content::Names(entries) => (
                format!("block {}  \u{00B7}  name table", block.block.index),
                format!(
                    "{} strings  \u{00B7}  {} bytes",
                    entries.len(),
                    block.block.len
                ),
                !entries.is_empty(),
                Tone::Normal,
            ),
            pmap::Content::Opaque { reason } => (
                format!("block {}  \u{00B7}  opaque", block.block.index),
                reason
                    .clone()
                    .unwrap_or_else(|| format!("{} bytes kept in the payload", block.block.len)),
                false,
                if reason.is_some() {
                    Tone::Warning
                } else {
                    Tone::Muted
                },
            ),
        };
        self.push(Row {
            depth: 1,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable,
            tone,
        });
        match &block.content {
            pmap::Content::Instances { records, .. } => {
                for record in records.iter() {
                    self.pmap_record_rows(2, record);
                }
            }
            pmap::Content::Names(entries) => {
                for entry in entries.iter() {
                    let (text, tone) = match &entry.text {
                        Ok(text) => (format!("\"{text}\""), Tone::Normal),
                        Err(reason) => (reason.clone(), Tone::Warning),
                    };
                    self.push(Row {
                        depth: 2,
                        label: format!("{:#x}", entry.offset),
                        copy: text.clone(),
                        detail: text,
                        expandable: false,
                        tone,
                    });
                }
            }
            pmap::Content::Opaque { .. } => {}
        }
    }

    fn pmap_record_rows(&mut self, depth: usize, record: &pmap::Instance) {
        let label = format!("record {}  \u{00B7}  {:#x}", record.index, record.offset);
        let detail = format!("{} fields", record.fields.len());
        self.push(Row {
            depth,
            copy: format!("{label}  {detail}"),
            label,
            detail,
            expandable: !record.fields.is_empty(),
            tone: Tone::Normal,
        });
        for field in &record.fields {
            let label = pmap_field_label(&field.field, self.names);
            let (text, tone) = pmap_value_text(&field.value, self.names);
            // The detail shortens a sampled value; the clipboard does not.
            let copy = format!(
                "{label} = {}",
                pmap_value_copy_text(&field.value, self.names)
            );
            self.push(Row {
                depth: depth + 1,
                copy,
                label,
                detail: format!("{text}  \u{00B7}  {} B", field.extent),
                expandable: false,
                tone,
            });
        }
    }

    fn pmap_identifier_rows(&mut self, identifiers: &pmap::Identifiers) {
        let entries: usize = identifiers
            .tables
            .iter()
            .map(|table| table.entries.len())
            .sum();
        let mut detail = format!(
            "{} tables  \u{00B7}  {entries} entries  \u{00B7}  body {} bytes",
            identifiers.tables.len(),
            identifiers.body_len
        );
        if let Some(leading) = identifiers.leading {
            detail.push_str(&format!("  \u{00B7}  leading {leading}"));
        }
        if !identifiers.parsed {
            detail.push_str("  \u{00B7}  the body did not tile into tables");
        }
        let tag = String::from_utf8_lossy(&identifiers.tag).into_owned();
        let tone = if identifiers.parsed {
            Tone::Normal
        } else {
            Tone::Warning
        };
        self.push(Row {
            depth: 1,
            copy: format!("{tag}  {detail}"),
            label: tag,
            detail,
            expandable: !identifiers.tables.is_empty(),
            tone,
        });
        for table in identifiers.tables.iter() {
            let label = table
                .id
                .map_or_else(|| "table".to_string(), |id| format!("table 0x{id:08X}"));
            let detail = format!("{} entries  \u{00B7}  16 B each", table.entries.len());
            self.push(Row {
                depth: 2,
                copy: format!("{label}  {detail}"),
                label,
                detail,
                expandable: false,
                tone: Tone::Muted,
            });
        }
    }
}

#[cfg(test)]
mod tests;
