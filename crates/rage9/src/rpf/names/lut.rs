//! Leonida Forge LUT: a versioned, namespace-specific text file of keys and
//! the text discovered for them.
//!
//! The first records are declarations:
//!
//! ```text
//! # leonida-forge-lut: 6
//! # namespace: hash64
//! ```
//!
//! A version 6 record has three fields and one meaning:
//!
//! ```text
//! 0x…<TAB>levels/props/a<TAB>filename
//! 0x…<TAB>Position<TAB>identifier
//! 0x…<TAB>unused text<TAB>text
//! 0x…<TAB><TAB>                        a key no known text reproduces
//! ```
//!
//! The use states what the text is for, and one text may serve more than one
//! purpose; the uses are then comma-separated in the fixed order `filename`,
//! `identifier`, `text`. A key nothing names keeps both trailing columns empty.
//! A reader asks for the use its context needs, so a dialogue line is never
//! taken for a file name.
//!
//! Version 7 appends an optional fourth field, a native context:
//!
//! ```text
//! 0x…<TAB>Position<TAB>identifier<TAB>structure:0x12345678
//! 0x…<TAB>Rotation<TAB>identifier<TAB>enumeration:0x87654321
//! 0x…<TAB>global name<TAB>identifier
//! ```
//!
//! The fourth field is absent for a global mapping. A context is parsed by
//! [`NameContext`] and is never inferred from a hash, a path or a discovery
//! position. An unresolved key has no context in version 7.
//!
//! Version 8 states the role of every record, including a key no text
//! resolves:
//!
//! ```text
//! 0x…<TAB>levels/props/a<TAB>filename
//! 0x…<TAB>Position<TAB>identifier<TAB>structure:0x12345678
//! 0x…<TAB><TAB>text                     a role proved, no text resolved
//! 0x…<TAB><TAB>filename<TAB>structure:0x12345678
//! 0x…<TAB>Position<TAB>identifier
//! 0x…<TAB><TAB>text                     beside the identifier above
//! ```
//!
//! A key may carry a name in one role and an unresolved association in
//! another; one association never hides the other. The roles column is the
//! fixed-order comma list of `filename`, `identifier` and `text`, or `unknown`
//! for evidence that establishes no role. `unknown` is readable but a
//! native-only export must not write it.
//!
//! Versions 1 to 7 are still read. A version 1 to 4 name record is a file name;
//! a version 5 record states no use and reads as `unknown`, which a lookup
//! accepts only as a fallback.
//!
//! Hashes use a `0x` prefix, exactly 16 digits for `hash64` and exactly 8 for
//! `key32`, in uppercase. Texts are UTF-8 display strings without control
//! characters and keep their internal spaces. Records are sorted by hash, then
//! text. Exact duplicates are dropped; different text for one hash is kept as
//! separate candidates.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor};
use std::path::Path;

use super::context::NameContext;
use super::lines::LineReader;
use super::table::{checked_name, normalized};
use super::uses::Use;
use super::verify::verifies;
use super::{Class, Key, hash64, joaat};

/// The format version written when every record is a filename name.
pub const VERSION: u32 = 1;
/// The format version written when at least one key has no text.
pub const VERSION_UNNAMED: u32 = 2;
/// The format version written when at least one record is a general string.
pub const VERSION_STRINGS: u32 = 3;
/// The format version written when at least one record states how its key was
/// established.
pub const VERSION_EVIDENCE: u32 = 4;
/// The format version that holds only `hash<TAB>text` records, where the text
/// itself reproduces the key. It carries no extension, no placeholder and no
/// evidence: a reader appends the extension its entry type establishes.
pub const VERSION_STEMS: u32 = 5;
/// The format version that adds the use column: `hash<TAB>text<TAB>use`.
///
/// The use states what the text is for — a file name, an identifier or a stored
/// value — so a reader can ask for the kind of string its context needs. It is
/// not a confidence or evidence field: a record either names something or does
/// not. A key with no text leaves both trailing columns empty, because a key
/// nothing names has no use either.
pub const VERSION_USES: u32 = 6;
/// The format version that adds an optional native context column:
/// `hash<TAB>text<TAB>use[<TAB>context]`.
///
/// A global mapping omits the fourth field. A context is a native owner, not
/// evidence or confidence, and an unresolved key has none.
pub const VERSION_CONTEXT: u32 = 7;
/// The format version that states the role of every association, including a
/// key no text resolves: `hash<TAB>text<TAB>roles[<TAB>context]`.
///
/// An empty text with a roles column is an unresolved association: the file
/// states that this installation holds the key in that role and that no known
/// text reproduces it. A key may hold a resolved and an unresolved role at the
/// same time, in the same context or in different ones.
pub const VERSION_ROLES: u32 = 8;

const VERSION_MARKER: &str = "# leonida-forge-lut:";
const NAMESPACE_MARKER: &str = "# namespace:";

/// Whether `bytes` start with a LUT declaration after an optional BOM and
/// leading blank or comment lines.
pub fn is_lut(bytes: &[u8]) -> bool {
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
/// The only third field a version 3 record may carry.
const STRING_KIND: &str = "string";
/// The record kinds a version 4 field may carry.
const NAME_KIND: &str = "name";
const UNNAMED_KIND: &str = "unnamed";
/// The placeholder text of an unnamed version 4 record.
const NO_TEXT: &str = "*";

/// A role the installation establishes for a key that no text resolves.
///
/// The role survives independently of any name: a key named in one role may
/// still hold an unresolved association in another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Unresolved {
    pub hash: Key,
    pub uses: Use,
    /// The native owner the role was proved in. `None` is global.
    pub context: Option<NameContext>,
}

#[derive(Debug)]
pub enum LutError {
    Io(io::Error),
    Invalid { line: usize, message: String },
}

impl fmt::Display for LutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LutError::Io(err) => err.fmt(f),
            LutError::Invalid { line, message } => write!(f, "line {line}: {message}"),
        }
    }
}

impl std::error::Error for LutError {}

impl From<io::Error> for LutError {
    fn from(err: io::Error) -> Self {
        LutError::Io(err)
    }
}

/// Whether the text itself, without stripping anything, reproduces the key.
///
/// A version 5 record must satisfy this. The extension is not part of the
/// text, so a reader supplies it from the entry type; a text that needs its
/// stem hashed would leave the reader unable to tell the two apart.
pub fn reproduces(text: &str, key: Key) -> bool {
    match key {
        Key::Hash64(hash) => hash64(text.as_bytes()) == hash,
        Key::Key32(value) => joaat(text.as_bytes()) == value,
        Key::Metadata32(value) => crate::schema::identifier_hash(text.as_bytes()) == value,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LutEntry {
    pub hash: Key,
    pub name: String,
    /// What the name is used for.
    pub uses: Use,
    /// The native owner this name belongs to. `None` is global.
    pub context: Option<NameContext>,
    /// Whether hashing the name or its stem reproduces `hash`.
    pub verified: bool,
}

/// A matched text that is not a suitable filename.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LutString {
    pub hash: Key,
    pub text: String,
    /// What the text is used for. A version 5 record reads as [`Use::UNKNOWN`].
    pub uses: Use,
    /// The native owner this text belongs to. `None` is global.
    pub context: Option<NameContext>,
    /// Whether hashing the text reproduces `hash`.
    pub verified: bool,
}

/// One namespace with its records, in canonical order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lut {
    namespace: Class,
    /// Filename-safe names.
    entries: Vec<LutEntry>,
    /// Other matched text.
    strings: Vec<LutString>,
    /// Roles proved for keys no text resolves, in canonical order.
    unresolved: Vec<Unresolved>,
    /// Whether this is a version 5 or 6 file: every record is a stem the text
    /// itself reproduces, and the key set and extensions are not part of it.
    stems: bool,
    duplicates: usize,
    /// Texts a writer was given and did not write because they do not reproduce
    /// their key or cannot fit a record line.
    rejected: usize,
}

impl Lut {
    /// Reads a complete LUT. Malformed records and missing or conflicting
    /// declarations are errors.
    pub fn read(path: &Path) -> Result<Self, LutError> {
        Self::parse_reader(BufReader::new(fs::File::open(path)?))
    }

    /// Parses a complete byte slice. A slice cannot fail to read, so this
    /// convenience form delegates to [`Lut::parse_reader`].
    pub fn parse(bytes: &[u8]) -> Result<Self, LutError> {
        Self::parse_reader(Cursor::new(bytes))
    }

    /// Parses records from `reader` through EOF. A record may cross a buffer
    /// boundary and has no line-size ceiling. I/O errors are returned, never
    /// treated as EOF.
    pub fn parse_reader<R: BufRead>(reader: R) -> Result<Self, LutError> {
        let mut version = None;
        let mut namespace = None;
        let mut entries = Vec::new();
        let mut strings: Vec<LutString> = Vec::new();
        let mut unresolved: Vec<Unresolved> = Vec::new();
        let mut named_seen = HashSet::new();
        let mut string_seen: HashSet<(Key, String, Option<NameContext>)> = HashSet::new();
        let mut string_at: HashMap<(Key, String, Option<NameContext>), usize> = HashMap::new();
        let mut role_at: HashMap<(Key, Option<NameContext>, &'static str), String> = HashMap::new();
        let mut unresolved_at: HashMap<(Key, Option<NameContext>), usize> = HashMap::new();
        let mut duplicates = 0;
        let mut stems = false;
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
                if !matches!(
                    declared,
                    VERSION
                        | VERSION_UNNAMED
                        | VERSION_STRINGS
                        | VERSION_EVIDENCE
                        | VERSION_STEMS
                        | VERSION_USES
                        | VERSION_CONTEXT
                        | VERSION_ROLES
                ) {
                    return Err(invalid(
                        line_number,
                        &format!(
                            "unsupported format version {declared}; expected {VERSION}, \
                             {VERSION_UNNAMED}, {VERSION_STRINGS}, {VERSION_EVIDENCE}, \
                             {VERSION_STEMS}, {VERSION_USES}, {VERSION_CONTEXT} or \
                             {VERSION_ROLES}"
                        ),
                    ));
                }
                // Two declarations would make the record forms ambiguous, and a
                // reader that guessed would drop the records of one of them.
                match version {
                    Some(previous) if previous != declared => {
                        return Err(invalid(line_number, "the format version is declared twice"));
                    }
                    _ => {}
                }
                version = Some(declared);
                stems = declared >= VERSION_STEMS;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix(NAMESPACE_MARKER) {
                let declared = Class::parse_namespace(rest.trim())
                    .ok_or_else(|| invalid(line_number, "the namespace is not hash64 or key32"))?;
                match namespace {
                    Some(previous) if previous != declared => {
                        return Err(invalid(line_number, "the namespace is declared twice"));
                    }
                    _ => namespace = Some(declared),
                }
                continue;
            }
            if trimmed.starts_with('#') {
                continue;
            }
            let namespace = namespace
                .ok_or_else(|| invalid(line_number, "a record appears before the namespace"))?;
            let declared_version = version.ok_or_else(|| {
                invalid(line_number, "a record appears before the format version")
            })?;
            let fields: Vec<&str> = text.split('\t').collect();
            if declared_version < VERSION_EVIDENCE && fields.len() > 3 {
                return Err(invalid(
                    line_number,
                    "a record with a fourth field needs version 4",
                ));
            }
            if declared_version == VERSION_EVIDENCE && fields.len() != 4 {
                return Err(invalid(
                    line_number,
                    "a version 4 record needs a hash, a value, a kind and evidence",
                ));
            }
            if declared_version == VERSION_STEMS && !(1..=2).contains(&fields.len()) {
                return Err(invalid(
                    line_number,
                    "a version 5 record needs a hash and a text",
                ));
            }
            if declared_version == VERSION_USES && fields.len() != 3 {
                return Err(invalid(
                    line_number,
                    "a version 6 record needs a hash, a text and a use",
                ));
            }
            if declared_version == VERSION_CONTEXT && !(3..=4).contains(&fields.len()) {
                return Err(invalid(
                    line_number,
                    "a version 7 record needs a hash, a text, a use and an optional context",
                ));
            }
            if declared_version == VERSION_ROLES && !(3..=4).contains(&fields.len()) {
                return Err(invalid(
                    line_number,
                    "a version 8 record needs a hash, a text, roles and an optional context",
                ));
            }
            // A version 5 record may leave the text column empty. That is how a
            // key the table cannot name is written, and it reads as an unnamed
            // key, the same record version 2 writes without a tab.
            let fields: Vec<&str> = match fields.as_slice() {
                [hash, text] if declared_version == VERSION_STEMS && text.is_empty() => {
                    vec![hash]
                }
                _ => fields,
            };
            match fields.as_slice() {
                [hash, text_value, roles_field] if declared_version == VERSION_ROLES => {
                    parse_record(
                        hash,
                        text_value,
                        roles_field,
                        None,
                        false,
                        true,
                        namespace,
                        line_number,
                        &mut unresolved,
                        &mut unresolved_at,
                        &mut strings,
                        &mut string_at,
                        &mut string_seen,
                        &mut role_at,
                        &mut duplicates,
                    )?;
                }
                [hash, text_value, roles_field, context_field]
                    if declared_version == VERSION_ROLES =>
                {
                    let context =
                        if context_field.is_empty() {
                            None
                        } else {
                            Some(NameContext::parse(context_field).ok_or_else(|| {
                                invalid(line_number, "the context is not canonical")
                            })?)
                        };
                    parse_record(
                        hash,
                        text_value,
                        roles_field,
                        context,
                        false,
                        true,
                        namespace,
                        line_number,
                        &mut unresolved,
                        &mut unresolved_at,
                        &mut strings,
                        &mut string_at,
                        &mut string_seen,
                        &mut role_at,
                        &mut duplicates,
                    )?;
                }
                [hash, text_value, use_field]
                    if matches!(declared_version, VERSION_USES | VERSION_CONTEXT) =>
                {
                    parse_record(
                        hash,
                        text_value,
                        use_field,
                        None,
                        true,
                        false,
                        namespace,
                        line_number,
                        &mut unresolved,
                        &mut unresolved_at,
                        &mut strings,
                        &mut string_at,
                        &mut string_seen,
                        &mut role_at,
                        &mut duplicates,
                    )?;
                }
                [hash, text_value, use_field, context_field]
                    if declared_version == VERSION_CONTEXT =>
                {
                    let context =
                        if context_field.is_empty() {
                            None
                        } else {
                            Some(NameContext::parse(context_field).ok_or_else(|| {
                                invalid(line_number, "the context is not canonical")
                            })?)
                        };
                    parse_record(
                        hash,
                        text_value,
                        use_field,
                        context,
                        true,
                        true,
                        namespace,
                        line_number,
                        &mut unresolved,
                        &mut unresolved_at,
                        &mut strings,
                        &mut string_at,
                        &mut string_seen,
                        &mut role_at,
                        &mut duplicates,
                    )?;
                }
                [hash] => {
                    if declared_version < VERSION_UNNAMED {
                        return Err(invalid(
                            line_number,
                            "a version 1 record needs a tab and a name",
                        ));
                    }
                    let hash = parse_hash(hash.trim(), namespace, line_number)?;
                    if unresolved_at.contains_key(&(hash, None)) {
                        duplicates += 1;
                        continue;
                    }
                    unresolved_at.insert((hash, None), unresolved.len());
                    unresolved.push(Unresolved {
                        hash,
                        uses: Use::UNKNOWN,
                        context: None,
                    });
                }
                [hash, name] => {
                    let hash = parse_hash(hash.trim(), namespace, line_number)?;
                    let name = checked_name(name).ok_or_else(|| {
                        invalid(line_number, "the name is empty or contains controls")
                    })?;
                    if declared_version >= VERSION_STEMS {
                        let string = LutString {
                            verified: reproduces(&name, hash),
                            hash,
                            text: name,
                            // A version 5 record states no use, so nothing about
                            // it is established beyond its text.
                            uses: Use::UNKNOWN,
                            context: None,
                        };
                        if !string_seen.insert((string.hash, string.text.clone(), None)) {
                            duplicates += 1;
                            continue;
                        }
                        strings.push(string);
                        continue;
                    }
                    let entry = LutEntry {
                        verified: verifies(&name, hash),
                        hash,
                        name,
                        // Every version 1 to 4 name record is a filename name.
                        uses: Use::FILENAME,
                        context: None,
                    };
                    if !named_seen.insert(entry.clone()) {
                        duplicates += 1;
                        continue;
                    }
                    entries.push(entry);
                }
                [hash, text_value, kind] => {
                    if declared_version < VERSION_STRINGS {
                        return Err(invalid(
                            line_number,
                            "a record with a third field needs version 3",
                        ));
                    }
                    if *kind != STRING_KIND {
                        return Err(invalid(
                            line_number,
                            &format!("the record kind is not '{STRING_KIND}'"),
                        ));
                    }
                    let hash = parse_hash(hash.trim(), namespace, line_number)?;
                    let text_value = checked_name(text_value).ok_or_else(|| {
                        invalid(line_number, "the text is empty or contains controls")
                    })?;
                    let string = LutString {
                        verified: verifies(&text_value, hash),
                        hash,
                        text: text_value,
                        // A version 3 string states no use.
                        uses: Use::UNKNOWN,
                        context: None,
                    };
                    if !string_seen.insert((string.hash, string.text.clone(), None)) {
                        duplicates += 1;
                        continue;
                    }
                    strings.push(string);
                }
                [hash, value, kind, evidence] => {
                    let hash = parse_hash(hash.trim(), namespace, line_number)?;
                    // Version 4 stated evidence per record. The table no longer
                    // models it, but a record that named an impossible pair was
                    // never valid and is still refused.
                    let evidence_fits = matches!(
                        (*kind, *evidence),
                        (NAME_KIND, "stored,literal")
                            | (STRING_KIND, "candidate")
                            | (UNNAMED_KIND, "baseline")
                    );
                    if !evidence_fits {
                        return Err(invalid(
                            line_number,
                            "the evidence does not fit the record kind",
                        ));
                    }
                    match *kind {
                        NAME_KIND => {
                            let name = checked_name(value).ok_or_else(|| {
                                invalid(line_number, "the name is empty or contains controls")
                            })?;
                            let entry = LutEntry {
                                verified: verifies(&name, hash),
                                hash,
                                name,
                                uses: Use::FILENAME,
                                context: None,
                            };
                            if !named_seen.insert(entry.clone()) {
                                duplicates += 1;
                                continue;
                            }
                            entries.push(entry);
                        }
                        STRING_KIND => {
                            let text_value = checked_name(value).ok_or_else(|| {
                                invalid(line_number, "the text is empty or contains controls")
                            })?;
                            let string = LutString {
                                verified: verifies(&text_value, hash),
                                hash,
                                text: text_value,
                                uses: Use::UNKNOWN,
                                context: None,
                            };
                            if !string_seen.insert((string.hash, string.text.clone(), None)) {
                                duplicates += 1;
                                continue;
                            }
                            strings.push(string);
                        }
                        UNNAMED_KIND if *value == NO_TEXT => {
                            if unresolved_at.contains_key(&(hash, None)) {
                                duplicates += 1;
                                continue;
                            }
                            unresolved_at.insert((hash, None), unresolved.len());
                            unresolved.push(Unresolved {
                                hash,
                                uses: Use::UNKNOWN,
                                context: None,
                            });
                        }
                        UNNAMED_KIND => {
                            return Err(invalid(
                                line_number,
                                &format!("an unnamed record holds '{NO_TEXT}', not a value"),
                            ));
                        }
                        other => {
                            return Err(invalid(
                                line_number,
                                &format!("the record kind '{other}' is not known"),
                            ));
                        }
                    }
                }
                _ => return Err(invalid(line_number, "the record has too many fields")),
            }
        }
        let version = version.ok_or_else(|| invalid(0, "the format version is missing"))?;
        if !matches!(
            version,
            VERSION
                | VERSION_UNNAMED
                | VERSION_STRINGS
                | VERSION_EVIDENCE
                | VERSION_STEMS
                | VERSION_USES
                | VERSION_CONTEXT
                | VERSION_ROLES
        ) {
            return Err(invalid(0, "unsupported format version"));
        }
        let namespace = namespace.ok_or_else(|| invalid(0, "the namespace is missing"))?;
        let mut table = Self {
            namespace,
            entries,
            strings,
            unresolved,
            stems,
            duplicates,
            rejected: 0,
        };
        table.sort();
        table.drop_covered_unresolved();
        Ok(table)
    }

    /// A role a resolved record already states is not also written as
    /// unresolved. Only the covered roles go: a key named as an identifier may
    /// still hold an unresolved text role, and dropping the whole record would
    /// lose that evidence.
    fn drop_covered_unresolved(&mut self) {
        if self.unresolved.is_empty() {
            return;
        }
        let mut covered: HashMap<(Key, Option<NameContext>), u8> = HashMap::new();
        for record in &self.strings {
            let slot = covered.entry((record.hash, record.context)).or_default();
            *slot |= record.uses.bits();
        }
        for entry in &self.entries {
            let slot = covered.entry((entry.hash, entry.context)).or_default();
            *slot |= entry.uses.bits();
        }
        let mut kept = Vec::with_capacity(self.unresolved.len());
        for mut record in self.unresolved.drain(..) {
            if let Some(cover) = covered.get(&(record.hash, record.context)) {
                // `unknown` is the empty set, so every version 6 and 7
                // unresolved key is covered by any name of the same key.
                let remaining = record.uses.bits() & !cover;
                record.uses = Use::from_bits(remaining).unwrap_or(Use::UNKNOWN);
                if record.uses.is_unknown() {
                    self.duplicates += 1;
                    continue;
                }
            }
            kept.push(record);
        }
        self.unresolved = kept;
    }

    fn sort(&mut self) {
        self.entries.sort_by(|a, b| {
            a.hash
                .value()
                .cmp(&b.hash.value())
                .then_with(|| a.context.cmp(&b.context))
                .then_with(|| a.name.cmp(&b.name))
        });
        self.strings.sort_by(|a, b| {
            a.hash
                .value()
                .cmp(&b.hash.value())
                .then_with(|| a.context.cmp(&b.context))
                .then_with(|| a.text.cmp(&b.text))
        });
        self.unresolved.sort_by(|a, b| {
            a.hash
                .value()
                .cmp(&b.hash.value())
                .then_with(|| a.context.cmp(&b.context))
                .then_with(|| a.uses.bits().cmp(&b.uses.bits()))
        });
    }

    /// Builds a canonical LUT from filename mappings.
    pub fn new(
        namespace: Class,
        mappings: impl IntoIterator<Item = (Key, String)>,
    ) -> Result<Self, LutError> {
        Self::with_matches(namespace, mappings, [], [])
    }

    /// [`Lut::new`] plus keys that have no text.
    pub fn with_unnamed(
        namespace: Class,
        mappings: impl IntoIterator<Item = (Key, String)>,
        unnamed: impl IntoIterator<Item = Key>,
    ) -> Result<Self, LutError> {
        Self::with_matches(namespace, mappings, [], unnamed)
    }

    /// [`Lut::new`] plus general string records and keys with no text. Text
    /// that already has a filename record is not repeated as a string.
    pub fn with_matches(
        namespace: Class,
        mappings: impl IntoIterator<Item = (Key, String)>,
        strings: impl IntoIterator<Item = (Key, String)>,
        unnamed: impl IntoIterator<Item = Key>,
    ) -> Result<Self, LutError> {
        Self::with_records(namespace, mappings, strings, unnamed)
    }

    fn with_records(
        namespace: Class,
        mappings: impl IntoIterator<Item = (Key, String)>,
        strings: impl IntoIterator<Item = (Key, String)>,
        unnamed: impl IntoIterator<Item = Key>,
    ) -> Result<Self, LutError> {
        let mut entries = Vec::new();
        let mut named_seen = HashSet::new();
        let mut duplicates = 0;
        for (hash, name) in mappings {
            if hash.class() != namespace {
                return Err(invalid(
                    0,
                    &format!(
                        "{} is not a {} key",
                        hash.canonical(),
                        namespace.namespace()
                    ),
                ));
            }
            let name = checked_name(&name)
                .ok_or_else(|| invalid(0, "a name is empty or contains controls"))?;
            let entry = LutEntry {
                verified: verifies(&name, hash),
                hash,
                name,
                uses: Use::FILENAME,
                context: None,
            };
            if !named_seen.insert(entry.clone()) {
                duplicates += 1;
                continue;
            }
            entries.push(entry);
        }
        let mut named_keys: HashSet<Key> = entries.iter().map(|entry| entry.hash).collect();
        let mut string_records = Vec::new();
        let mut string_seen: HashSet<(Key, String, Option<NameContext>)> = HashSet::new();
        for (hash, text) in strings {
            if hash.class() != namespace {
                return Err(invalid(
                    0,
                    &format!(
                        "{} is not a {} key",
                        hash.canonical(),
                        namespace.namespace()
                    ),
                ));
            }
            let text = checked_name(&text)
                .ok_or_else(|| invalid(0, "a string record is empty or contains controls"))?;
            let record = LutString {
                verified: verifies(&text, hash),
                hash,
                text,
                uses: Use::UNKNOWN,
                context: None,
            };
            if entries
                .iter()
                .any(|entry| entry.hash == hash && entry.name == record.text)
                || !string_seen.insert((record.hash, record.text.clone(), None))
            {
                duplicates += 1;
                continue;
            }
            named_keys.insert(hash);
            string_records.push(record);
        }
        let mut keys = Vec::new();
        let mut key_seen = HashSet::new();
        for key in unnamed {
            if key.class() != namespace {
                return Err(invalid(
                    0,
                    &format!("{} is not a {} key", key.canonical(), namespace.namespace()),
                ));
            }
            if named_keys.contains(&key) || !key_seen.insert(key) {
                continue;
            }
            keys.push(Unresolved {
                hash: key,
                uses: Use::UNKNOWN,
                context: None,
            });
        }
        let mut table = Self {
            namespace,
            entries,
            strings: string_records,
            unresolved: keys,
            stems: false,
            duplicates,
            rejected: 0,
        };
        table.sort();
        table.drop_covered_unresolved();
        Ok(table)
    }

    /// A version 7 table: `hash<TAB>text<TAB>use[<TAB>context]`, where the text
    /// reproduces the key as written.
    ///
    /// A text its own namespace's function does not reproduce, and a text no
    /// record line can hold, are dropped and counted by [`Lut::rejected`], so no
    /// reader has to guess which rule a line obeys and no writer can lose a
    /// record without saying so. In a path namespace texts that differ only
    /// under the hash's ASCII case and separator folding name the same thing,
    /// so only the first spelling of each is kept and the uses of both are
    /// merged. A metadata identifier does not fold, so its spellings stay
    /// distinct.
    ///
    /// An empty text is an unresolved key: the table states that this
    /// installation stores the key and that no known text reproduces it. Both
    /// trailing columns are then empty, because a key with no text has no use.
    pub fn stems(
        namespace: Class,
        mappings: impl IntoIterator<Item = (Key, String, Use)>,
    ) -> Result<Self, LutError> {
        Self::stems_with_context(
            namespace,
            mappings
                .into_iter()
                .map(|(hash, text, uses)| (hash, text, uses, None)),
        )
    }

    /// A version 8 table. A record with a native context is kept separate from
    /// the same text and role in another context, and from the global record.
    pub fn stems_with_context(
        namespace: Class,
        mappings: impl IntoIterator<Item = (Key, String, Use, Option<NameContext>)>,
    ) -> Result<Self, LutError> {
        let mut records: Vec<LutString> = Vec::new();
        let mut unresolved: Vec<Unresolved> = Vec::new();
        let mut unresolved_at: HashMap<(Key, Option<NameContext>), usize> = HashMap::new();
        let mut folded: BTreeMap<(Key, Vec<u8>, Option<NameContext>), usize> = BTreeMap::new();
        let mut role_at: BTreeMap<(Key, Option<NameContext>, &'static str), String> =
            BTreeMap::new();
        let mut duplicates = 0;
        let mut rejected = 0;
        for (hash, text, uses, context) in mappings {
            if hash.class() != namespace {
                return Err(invalid(
                    0,
                    &format!(
                        "{} is not a {} key",
                        hash.canonical(),
                        namespace.namespace()
                    ),
                ));
            }
            if text.is_empty() {
                match unresolved_at.get(&(hash, context)) {
                    Some(&index) => {
                        duplicates += 1;
                        unresolved[index].uses = unresolved[index].uses.union(uses);
                    }
                    None => {
                        unresolved_at.insert((hash, context), unresolved.len());
                        unresolved.push(Unresolved {
                            hash,
                            uses,
                            context,
                        });
                    }
                }
                continue;
            }
            let text = checked_name(&text)
                .ok_or_else(|| invalid(0, "a text is empty or contains controls"))?;
            // A text this namespace's function does not reproduce is dropped and
            // counted rather than written and contradicted by the file.
            if !reproduces(&text, hash) {
                rejected += 1;
                continue;
            }
            // One pair, one row. A second use for the same text adds to it
            // rather than becoming another row. A path namespace uses the same
            // ASCII case and separator folding as its hash; a metadata
            // identifier does not fold, so two spellings stay two records.
            let folded_text = if namespace == Class::Metadata32 {
                text.as_bytes().to_vec()
            } else {
                normalized(&text)
            };
            if let Some(&index) = folded.get(&(hash, folded_text.clone(), context)) {
                duplicates += 1;
                records[index].uses = records[index].uses.union(uses);
                continue;
            }
            let conflict = uses.words().iter().any(|role| {
                role_at
                    .get(&(hash, context, role))
                    .is_some_and(|existing| existing != &text)
            });
            if conflict {
                rejected += 1;
                continue;
            }
            for role in uses.words() {
                role_at.insert((hash, context, role), text.clone());
            }
            folded.insert((hash, folded_text, context), records.len());
            records.push(LutString {
                verified: true,
                hash,
                text,
                uses,
                context,
            });
        }
        let mut table = Self {
            namespace,
            entries: Vec::new(),
            strings: records,
            unresolved,
            stems: true,
            duplicates,
            rejected,
        };
        table.sort();
        table.drop_covered_unresolved();
        Ok(table)
    }

    /// Rebuilds a table from records the built-in generator stored.
    ///
    /// The records are the parsed records of one source, so the result is the
    /// same table [`Lut::parse`] returned for that file. It exists for the
    /// `debug names audit` command, which reports on the tables the
    /// application carries; resolution does not use it.
    pub(crate) fn from_parts(
        namespace: Class,
        entries: Vec<LutEntry>,
        strings: Vec<LutString>,
        unresolved: Vec<Unresolved>,
        stems: bool,
        duplicates: usize,
    ) -> Self {
        let mut table = Self {
            namespace,
            entries,
            strings,
            unresolved,
            stems,
            duplicates,
            rejected: 0,
        };
        table.sort();
        table
    }

    pub fn namespace(&self) -> Class {
        self.namespace
    }

    /// Filename-safe names, in canonical order.
    pub fn entries(&self) -> &[LutEntry] {
        &self.entries
    }

    /// General matched text, in canonical order.
    pub fn strings(&self) -> &[LutString] {
        &self.strings
    }

    /// Roles proved for keys that no text resolves, in canonical order.
    ///
    /// A record here states that the installation holds the key in that role
    /// and that no known text reproduces it. The same key may also appear in
    /// [`Lut::strings`] under a different role.
    pub fn unresolved(&self) -> &[Unresolved] {
        &self.unresolved
    }

    /// The keys that hold at least one unresolved role, without repeats, in
    /// ascending order.
    pub fn unresolved_keys(&self) -> Vec<Key> {
        let mut keys: Vec<Key> = self.unresolved.iter().map(|record| record.hash).collect();
        keys.sort_by_key(|key| key.value());
        keys.dedup();
        keys
    }

    /// Whether this is a version 5 table, whose records are stems the text
    /// itself reproduces and which carries no key set and no evidence.
    pub fn is_stems(&self) -> bool {
        self.stems
    }

    pub fn duplicates(&self) -> usize {
        self.duplicates
    }

    /// Texts a writer did not write because they do not reproduce their key.
    pub fn rejected(&self) -> usize {
        self.rejected
    }

    pub fn verified(&self) -> usize {
        self.entries.iter().filter(|entry| entry.verified).count()
            + self.strings.iter().filter(|string| string.verified).count()
    }

    /// Every record, named or not.
    pub fn records(&self) -> usize {
        self.entries.len() + self.strings.len() + self.unresolved.len()
    }

    pub fn verified_strings(&self) -> usize {
        self.strings.iter().filter(|string| string.verified).count()
    }

    /// Distinct keys that have a filename role.
    ///
    /// A version 5 to 8 table holds every name in [`Lut::strings`] with its
    /// role, so counting [`Lut::entries`] alone would report zero. The count of
    /// distinct keys with any text, whatever the role, is
    /// [`Lut::keys_with_text`].
    pub fn named_keys(&self) -> usize {
        self.entries
            .iter()
            .map(|entry| entry.hash)
            .chain(
                self.strings
                    .iter()
                    .filter(|string| string.uses.includes(Use::FILENAME))
                    .map(|string| string.hash),
            )
            .collect::<HashSet<_>>()
            .len()
    }

    /// Distinct keys that have any text, filename or string.
    pub fn keys_with_text(&self) -> usize {
        self.entries
            .iter()
            .map(|entry| entry.hash)
            .chain(self.strings.iter().map(|string| string.hash))
            .collect::<HashSet<_>>()
            .len()
    }

    /// Every key the LUT holds, named or not.
    pub fn keys(&self) -> usize {
        let keys: HashSet<Key> = self
            .entries
            .iter()
            .map(|entry| entry.hash)
            .chain(self.strings.iter().map(|string| string.hash))
            .chain(self.unresolved.iter().map(|record| record.hash))
            .collect();
        keys.len()
    }

    /// Canonical text: declarations, a blank line, then sorted records.
    ///
    /// A stems table is written as version 8, which states the role of an
    /// unresolved association instead of leaving the column empty. The older
    /// versions exist only so that a file written before this release can still
    /// be read; a table from a version 1 to 4 file keeps its older shape.
    pub fn to_text(&self) -> String {
        if self.stems {
            let mut text = format!(
                "{VERSION_MARKER} {VERSION_ROLES}\n{NAMESPACE_MARKER} {}\n\n",
                self.namespace.namespace()
            );
            // Named records and unresolved roles of one key are both written;
            // an unresolved role a name already covers was dropped on read.
            enum Row<'a> {
                Named(&'a LutString),
                Unresolved(&'a Unresolved),
            }
            let mut records: Vec<(Key, Option<NameContext>, u8, Row<'_>)> = self
                .strings
                .iter()
                .map(Row::Named)
                .chain(self.unresolved.iter().map(Row::Unresolved))
                .map(|row| {
                    let (hash, context, rank) = match &row {
                        Row::Named(record) => (record.hash, record.context, 0u8),
                        Row::Unresolved(record) => (record.hash, record.context, 1u8),
                    };
                    (hash, context, rank, row)
                })
                .collect();
            records.sort_by(|a, b| {
                a.0.value()
                    .cmp(&b.0.value())
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| match (&a.3, &b.3) {
                        (Row::Named(left), Row::Named(right)) => left.text.cmp(&right.text),
                        (Row::Unresolved(left), Row::Unresolved(right)) => {
                            left.uses.bits().cmp(&right.uses.bits())
                        }
                        _ => std::cmp::Ordering::Equal,
                    })
            });
            for (hash, context, _, row) in records {
                text.push_str(&hash.canonical());
                text.push('\t');
                let uses = match row {
                    Row::Named(record) => {
                        text.push_str(&record.text);
                        record.uses
                    }
                    Row::Unresolved(record) => record.uses,
                };
                text.push('\t');
                text.push_str(&uses.to_field());
                if let Some(context) = context {
                    text.push('\t');
                    text.push_str(&context.to_string());
                }
                text.push('\n');
            }
            return text;
        }
        let version = if !self.strings.is_empty() {
            VERSION_STRINGS
        } else if !self.unresolved.is_empty() {
            VERSION_UNNAMED
        } else {
            VERSION
        };
        let mut text = format!(
            "{VERSION_MARKER} {version}\n{NAMESPACE_MARKER} {}\n\n",
            self.namespace.namespace()
        );
        let mut entries = self.entries.iter().peekable();
        let mut strings = self.strings.iter().peekable();
        let mut unresolved = self.unresolved.iter().peekable();
        loop {
            let entry = entries.peek();
            let string = strings.peek();
            let key = unresolved.peek();
            let next = [
                entry.map(|entry| entry.hash.value()),
                string.map(|string| string.hash.value()),
                key.map(|record| record.hash.value()),
            ]
            .into_iter()
            .flatten()
            .min();
            let Some(value) = next else {
                break;
            };
            if let Some(entry) = entry.filter(|entry| entry.hash.value() == value) {
                text.push_str(&entry.hash.canonical());
                text.push('\t');
                text.push_str(&entry.name);
                text.push('\n');
                entries.next();
            } else if let Some(string) = string.filter(|string| string.hash.value() == value) {
                text.push_str(&string.hash.canonical());
                text.push('\t');
                text.push_str(&string.text);
                text.push('\t');
                text.push_str(STRING_KIND);
                text.push('\n');
                strings.next();
            } else if let Some(key) = key.filter(|record| record.hash.value() == value) {
                text.push_str(&key.hash.canonical());
                text.push('\n');
                unresolved.next();
            } else {
                break;
            }
        }
        text
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_record(
    hash: &str,
    text_value: &str,
    use_field: &str,
    context: Option<NameContext>,
    allow_roleless_unresolved: bool,
    strict_context: bool,
    namespace: Class,
    line: usize,
    unresolved: &mut Vec<Unresolved>,
    unresolved_at: &mut HashMap<(Key, Option<NameContext>), usize>,
    strings: &mut Vec<LutString>,
    string_at: &mut HashMap<(Key, String, Option<NameContext>), usize>,
    string_seen: &mut HashSet<(Key, String, Option<NameContext>)>,
    role_at: &mut HashMap<(Key, Option<NameContext>, &'static str), String>,
    duplicates: &mut usize,
) -> Result<(), LutError> {
    let hash = parse_hash(hash.trim(), namespace, line)?;
    if text_value.is_empty() {
        if allow_roleless_unresolved {
            if !use_field.is_empty() || context.is_some() {
                return Err(invalid(
                    line,
                    "a version 6 or 7 record without a text cannot state a use or a context",
                ));
            }
            match unresolved_at.get(&(hash, None)) {
                Some(&index) => {
                    *duplicates += 1;
                    unresolved[index].uses = Use::UNKNOWN;
                }
                None => {
                    unresolved_at.insert((hash, None), unresolved.len());
                    unresolved.push(Unresolved {
                        hash,
                        uses: Use::UNKNOWN,
                        context: None,
                    });
                }
            }
            return Ok(());
        }
        let uses = Use::parse(use_field).ok_or_else(|| {
            invalid(
                line,
                "an unresolved association needs a roles column of filename, identifier, text, unknown or a list",
            )
        })?;
        match unresolved_at.get(&(hash, context)) {
            Some(&index) => {
                *duplicates += 1;
                unresolved[index].uses = unresolved[index].uses.union(uses);
            }
            None => {
                unresolved_at.insert((hash, context), unresolved.len());
                unresolved.push(Unresolved {
                    hash,
                    uses,
                    context,
                });
            }
        }
        return Ok(());
    }
    let text = checked_name(text_value)
        .ok_or_else(|| invalid(line, "the text is empty, contains controls or is too long"))?;
    let uses = Use::parse(use_field).ok_or_else(|| {
        invalid(
            line,
            "the use is not filename, identifier, text, unknown or a list of them",
        )
    })?;
    if let Some(&index) = string_at.get(&(hash, text.clone(), context)) {
        *duplicates += 1;
        strings[index].uses = strings[index].uses.union(uses);
        for role in uses.words() {
            role_at
                .entry((hash, context, role))
                .or_insert_with(|| text.clone());
        }
        return Ok(());
    }
    if strict_context {
        for role in uses.words() {
            if let Some(existing) = role_at.get(&(hash, context, role))
                && existing != &text
            {
                return Err(invalid(line, "two texts claim the same role and context"));
            }
        }
    }
    string_at.insert((hash, text.clone(), context), strings.len());
    if !string_seen.insert((hash, text.clone(), context)) {
        *duplicates += 1;
        return Ok(());
    }
    for role in uses.words() {
        role_at.insert((hash, context, role), text.clone());
    }
    strings.push(LutString {
        verified: reproduces(&text, hash),
        hash,
        text,
        uses,
        context,
    });
    Ok(())
}

fn parse_hash(text: &str, namespace: Class, line: usize) -> Result<Key, LutError> {
    let hex = text
        .strip_prefix("0x")
        .ok_or_else(|| invalid(line, "the hash has no 0x prefix"))?;
    let width = namespace.width();
    if hex.len() != width {
        return Err(invalid(
            line,
            &format!(
                "a {} hash needs exactly {width} hexadecimal digits",
                namespace.namespace()
            ),
        ));
    }
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(line, "the hash is not hexadecimal"));
    }
    let value = u64::from_str_radix(hex, 16).map_err(|_| invalid(line, "the hash is invalid"))?;
    Ok(namespace.key(value))
}

fn invalid(line: usize, message: &str) -> LutError {
    LutError::Invalid {
        line,
        message: message.to_string(),
    }
}

#[cfg(test)]
#[path = "lut/tests.rs"]
mod tests;
#[cfg(test)]
#[path = "lut/unresolved_tests.rs"]
mod unresolved_tests;
#[cfg(test)]
#[path = "lut/v6_tests.rs"]
mod v6_tests;
#[cfg(test)]
#[path = "lut/v7_tests.rs"]
mod v7_tests;
