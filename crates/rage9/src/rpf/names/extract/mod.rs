//! Format-aware string and hash candidates from payload bytes.
//!
//! A structured document is parsed, not scanned: XML through `roxmltree`,
//! JSON through `serde_json`, RBF0 through this crate's parser. A document
//! that is too large, or that fails its parser, falls back to the streaming
//! scanner and records why. The scanner keeps its state between chunks, so a
//! candidate that spans a buffer boundary is not lost.
//!
//! A candidate is text worth testing against a stored key. A hash candidate is
//! a value the evidence identifies as a key: an explicit hexadecimal literal
//! of a namespace's exact width, or a number under a field name that says it
//! is one. Neither kind claims that a match is meaningful; hashing the text and
//! comparing it with a stored key is what does.
//!
//! Only text shaped like a name or a path is kept, and only ASCII text: a run of
//! bytes that happens to decode as letters is not evidence. Two counts make the
//! exclusions visible rather than silent. `excluded_short` is the number of
//! sequences shorter than the configured minimum: the length limit excluded
//! them, which is a limit and not a rejection. `rejected` is the number of
//! sequences at least that long that failed the shape rule or were not ASCII:
//! those were plausible and were filtered out.
//!
//! No candidate is dropped for being long or for being one of many. A value is
//! kept whole at any length, and the list is not cut short at a count; see
//! [`Limits`] for the two memory bounds that remain and [`Extracted::oversize`]
//! for the runs that could not be held.
//!
//! CDATA content is extracted, but `roxmltree` reports it as a text node, so
//! [`Origin::Text`] covers both and the distinction is not preserved.

use std::collections::HashSet;
use std::sync::OnceLock;

use crate::rpf::names::NameContext;
use std::sync::atomic::AtomicBool;

use super::table::is_checked_name;
use super::uses::Use;
use super::{Class, Key};

/// The largest document this module parses structurally. A larger payload is
/// scanned with the streaming scanner instead.
pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

/// Shortest run that can be text.
pub const MIN_LEN: usize = 4;
/// Most bytes of one run held in memory at a time.
pub const MAX_RUN_BYTES: usize = 64 * 1024 * 1024;
/// How many distinct texts the streaming scanner remembers to recognise a
/// repeat.
pub const DEDUPE_WINDOW: usize = 100_000;

/// What one extraction reads and remembers.
///
/// No candidate is dropped for being long or for being one of many: a caller
/// that stores evidence keeps a text whole and keys it by its digest. The
/// numbers here bound this process's memory, and neither loses a text in
/// silence.
///
/// - `min_len` is the shortest run that can be text at all.
/// - `max_run_bytes` is how many bytes of one run may be held. A longer run is
///   counted in [`Extracted::oversize`] instead of vanishing.
/// - `dedupe_window` is how many distinct texts the scanner keeps to recognise
///   a repeat of one already reported. The window is emptied when it is full,
///   so a text may be reported again; the store merges the repeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub min_len: usize,
    pub max_run_bytes: usize,
    pub dedupe_window: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            min_len: MIN_LEN,
            max_run_bytes: MAX_RUN_BYTES,
            dedupe_window: DEDUPE_WINDOW,
        }
    }
}

/// How the bytes of a payload are decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16Be => "utf-16be",
        }
    }
}

/// The parser chosen for a payload, from its bytes and its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Xml,
    Json,
    Ini,
    Toml,
    Yaml,
    /// A delimited text table, by its separator byte.
    Delimited(u8),
    Rbf0,
    Text(Encoding),
    Binary,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Xml => "xml",
            Kind::Json => "json",
            Kind::Ini => "ini",
            Kind::Toml => "toml",
            Kind::Yaml => "yaml",
            Kind::Delimited(b',') => "csv",
            Kind::Delimited(b'\t') => "tsv",
            Kind::Delimited(_) => "delimited",
            Kind::Rbf0 => "rbf0",
            Kind::Text(Encoding::Utf8) => "text",
            Kind::Text(Encoding::Utf16Le) => "text-utf16le",
            Kind::Text(Encoding::Utf16Be) => "text-utf16be",
            Kind::Binary => "binary",
        }
    }

    /// Whether [`extract`] parses the whole payload instead of streaming it.
    pub fn is_structural(self) -> bool {
        matches!(
            self,
            Kind::Xml | Kind::Json | Kind::Ini | Kind::Toml | Kind::Yaml | Kind::Delimited(_)
        )
    }
}

/// Where a candidate was written in its document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Origin {
    Element,
    AttributeName,
    AttributeValue,
    Text,
    PropertyName,
    Value,
    Field,
    Binary,
}

impl Origin {
    pub fn name(self) -> &'static str {
        match self {
            Origin::Element => "element",
            Origin::AttributeName => "attribute_name",
            Origin::AttributeValue => "attribute_value",
            Origin::Text => "text",
            Origin::PropertyName => "property_name",
            Origin::Value => "value",
            Origin::Field => "field",
            Origin::Binary => "binary",
        }
    }

    /// The role a syntactic position establishes.
    ///
    /// The position is what the document itself declares: a tag, attribute or
    /// property name names a schema item, while a text node or value is stored
    /// data. A byte run that no parser placed establishes nothing. The role is
    /// never taken from the text's shape, its hash namespace or a later match.
    pub fn uses(self) -> Use {
        match self {
            Origin::Element | Origin::AttributeName | Origin::PropertyName | Origin::Field => {
                Use::IDENTIFIER
            }
            Origin::AttributeValue | Origin::Text | Origin::Value => Use::TEXT,
            Origin::Binary => Use::UNKNOWN,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Candidate {
    pub text: String,
    pub origin: Origin,
    /// What the position the text was read from establishes. A value is
    /// [`Use::TEXT`] because the document stores it as a value; a name is
    /// [`Use::IDENTIFIER`] because the document uses it to name a schema item;
    /// a byte run no parser placed is [`Use::UNKNOWN`] because nothing about
    /// its function is established.
    pub uses: Use,
    /// The native owner a structural parser established. `None` is the
    /// context-free fallback for a position that does not state one.
    pub context: Option<NameContext>,
}

impl Candidate {
    /// A candidate from a position whose role the caller establishes itself,
    /// such as the name of a ZIP entry.
    pub fn with_use(text: impl Into<String>, origin: Origin, uses: Use) -> Self {
        Self {
            text: text.into(),
            origin,
            uses,
            context: None,
        }
    }
}

/// A value the scanner identifies as a key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HashCandidate {
    pub key: Key,
    /// Stable identifier of how it was found, such as `hex_literal`.
    pub method: &'static str,
    /// The containing field, property or attribute, when there is one.
    pub field: Option<String>,
}

/// A payload's candidates and what the extraction could not do.
#[derive(Debug, Default)]
pub struct Extracted {
    /// Whether the structural parser ran. `false` means the payload was
    /// scanned instead.
    pub parsed: bool,
    pub candidates: Vec<Candidate>,
    pub hashes: Vec<HashCandidate>,
    pub warnings: Vec<String>,
    /// Runs longer than `Limits::max_run_bytes`, which could not be held in
    /// memory and so were not classified.
    pub oversize: u64,
    /// Sequences at least `Limits::min_len` bytes long that failed
    /// [`candidate_shape`] or were not ASCII. A run shorter than the minimum is
    /// counted in `excluded_short` instead, because the length limit excluded
    /// it rather than a filter rejecting it.
    pub rejected: u64,
    /// Sequences shorter than `Limits::min_len`, which were never candidates.
    pub excluded_short: u64,
}

/// Chooses a parser from the payload's leading bytes and its extension. The
/// bytes may be a prefix: only signatures and a BOM are read.
pub fn detect(bytes: &[u8], extension: Option<&str>) -> Kind {
    if crate::rbf0::is_rbf0(bytes) {
        return Kind::Rbf0;
    }
    let (text, encoding) = decode(bytes);
    let head = text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    if head.starts_with('<') {
        return Kind::Xml;
    }
    if head.starts_with('{') || head.starts_with('[') {
        return Kind::Json;
    }
    match extension.map(|value| value.to_ascii_lowercase()).as_deref() {
        Some("xml" | "xsd" | "xsl" | "svg") => return Kind::Xml,
        Some("json" | "jsonl" | "geojson") => return Kind::Json,
        Some("ini" | "cfg" | "conf" | "properties" | "meta" | "config") => return Kind::Ini,
        Some("toml") => return Kind::Toml,
        Some("yaml" | "yml") => return Kind::Yaml,
        Some("csv") => return Kind::Delimited(b','),
        Some("tsv" | "tab") => return Kind::Delimited(b'\t'),
        Some(
            "txt" | "md" | "log" | "shader" | "hlsl" | "hlsli" | "fx" | "fxh" | "glsl" | "wgsl"
            | "cs" | "lua" | "js" | "ts" | "ps1" | "bat" | "cmd" | "h" | "hpp" | "c" | "cpp",
        ) => return Kind::Text(encoding),
        _ => {}
    }
    if looks_textual(bytes) {
        Kind::Text(encoding)
    } else {
        Kind::Binary
    }
}

/// Extracts from `bytes` with the parser `kind` selects. A structural parser
/// that fails leaves `parsed` false, a warning and a streaming scan of the
/// same bytes, so a candidate is never skipped because a document is broken.
pub fn extract(kind: Kind, bytes: &[u8], limits: Limits) -> Extracted {
    let mut out = Extracted::default();
    match kind {
        Kind::Xml => {
            if !extract_xml(bytes, limits, &mut out) {
                scan_whole(decode(bytes).1, bytes, limits, &mut out);
            }
        }
        Kind::Json => {
            if !extract_json(bytes, limits, &mut out) {
                scan_whole(decode(bytes).1, bytes, limits, &mut out);
            }
        }
        Kind::Ini => extract_lines(bytes, LineKind::Ini, true, limits, &mut out),
        Kind::Toml => {
            if !extract_toml(bytes, limits, &mut out) {
                extract_lines(bytes, LineKind::Toml, false, limits, &mut out);
            }
        }
        Kind::Yaml => {
            if !extract_yaml(bytes, limits, &mut out) {
                extract_lines(bytes, LineKind::Yaml, false, limits, &mut out);
            }
        }
        Kind::Delimited(separator) => extract_delimited(bytes, separator, limits, &mut out),
        Kind::Rbf0 => {
            if !extract_rbf0(bytes, limits, &mut out) {
                scan_whole(decode(bytes).1, bytes, limits, &mut out);
            }
        }
        Kind::Text(encoding) => scan_whole(encoding, bytes, limits, &mut out),
        Kind::Binary => scan_whole(Encoding::Utf8, bytes, limits, &mut out),
    }
    out
}

/// The scanner used for payloads that are streamed or scanned.
///
/// `drain` after each chunk to bound memory: the returned candidates belong to
/// the caller from then on. The same text is never returned twice by one
/// scanner.
///
/// A binary payload yields hundreds of millions of runs, and almost every one
/// of them is too short or wrongly shaped to be a candidate. The scanner
/// therefore treats a run as a range of the chunk it came from and builds a
/// string only for a run that survives every rule; the two counters make the
/// ones that did not survive visible.
pub struct Scanner {
    kind: Kind,
    limits: Limits,
    /// Whether a run's bytes lie in the buffer as they are. A UTF-8 payload
    /// holds them; a UTF-16 one interleaves zero bytes, so its runs are
    /// assembled from their characters instead.
    narrow: bool,
    /// Bytes of the run in progress that the chunk being scanned does not
    /// hold, because the run began in an earlier one.
    carry: Vec<u8>,
    /// Bytes of the run in progress, carried or not.
    run_bytes: usize,
    /// The run in progress has grown past `max_run_bytes`, so it cannot be held
    /// in memory and its bytes are released.
    overflow: bool,
    /// A character cut off by the end of the last chunk.
    tail: Vec<u8>,
    /// The UTF-16 name-character policy for the BMP, built once per process.
    bmp_names: &'static [u64; 1024],
    /// Texts already reported, so a repeat is not reported again. The window is
    /// emptied when it reaches `Limits::dedupe_window`: a repeat after that is
    /// reported a second time and merged by the store, never lost.
    seen: HashSet<String>,
    out: Vec<Candidate>,
    oversize: u64,
    rejected: u64,
    excluded_short: u64,
}

impl Scanner {
    pub fn new(kind: Kind, limits: Limits) -> Self {
        let narrow = !matches!(kind, Kind::Text(Encoding::Utf16Le | Encoding::Utf16Be));
        let bmp_names = if narrow {
            &EMPTY_BMP_TABLE
        } else {
            bmp_name_table()
        };
        Self {
            kind,
            limits,
            narrow,
            carry: Vec::new(),
            run_bytes: 0,
            overflow: false,
            tail: Vec::new(),
            bmp_names,
            seen: HashSet::new(),
            out: Vec::new(),
            oversize: 0,
            rejected: 0,
            excluded_short: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if self.tail.is_empty() {
            let consumed = self.scan(chunk);
            self.tail.extend_from_slice(&chunk[consumed..]);
        } else {
            // A character was cut off by the last chunk. Joining costs one copy
            // of the tail and nothing else.
            let mut joined = std::mem::take(&mut self.tail);
            joined.extend_from_slice(chunk);
            let consumed = self.scan(&joined);
            self.tail = joined.split_off(consumed);
        }
    }

    /// Closes the run in progress and reports nothing further. A character cut
    /// off by the end of the input cannot be a candidate.
    pub fn finish(&mut self) {
        self.tail.clear();
        if self.run_bytes > 0 {
            let carry = std::mem::take(&mut self.carry);
            self.close(&carry);
            self.carry = carry;
        }
        self.carry.clear();
        self.run_bytes = 0;
        self.overflow = false;
    }

    pub fn drain(&mut self) -> Vec<Candidate> {
        std::mem::take(&mut self.out)
    }

    /// Runs longer than `Limits::max_run_bytes`, which could not be held in
    /// memory and so were not classified.
    pub fn oversize(&self) -> u64 {
        self.oversize
    }

    /// Sequences at least the minimum length that the shape policy rejected,
    /// or that were not ASCII.
    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    /// Sequences shorter than the configured minimum, which were never
    /// candidates.
    pub fn excluded_short(&self) -> u64 {
        self.excluded_short
    }

    /// Scans one buffer and returns how many bytes it consumed. The rest start
    /// a character that the next buffer completes.
    fn scan(&mut self, buf: &[u8]) -> usize {
        if self.narrow {
            self.scan_narrow(buf)
        } else {
            match self.kind {
                Kind::Text(Encoding::Utf16Le) => self.scan_wide::<false>(buf),
                Kind::Text(Encoding::Utf16Be) => self.scan_wide::<true>(buf),
                _ => self.scan_narrow(buf),
            }
        }
    }

    fn scan_narrow(&mut self, buf: &[u8]) -> usize {
        let mut pos = 0usize;
        // Where the run in progress starts inside `buf`. A run carried from an
        // earlier buffer resumes at the start of it.
        let mut start = 0usize;
        while pos < buf.len() {
            match step_utf8(buf, pos) {
                Step::Name(width) => {
                    if self.run_bytes == 0 {
                        start = pos;
                    }
                    self.run_bytes += width;
                    if self.run_bytes > self.limits.max_run_bytes && !self.overflow {
                        // The run can no longer be held: its bytes are
                        // released and it is counted once as oversize
                        // rather than treated as a candidate or a
                        // rejection.
                        self.overflow = true;
                        self.oversize += 1;
                    }
                    pos += width;
                }
                Step::Break(width) => {
                    if self.run_bytes > 0 {
                        self.end_narrow_run(buf, start, pos);
                    }
                    pos += width;
                }
                Step::Incomplete => break,
            }
        }
        // The buffer ends inside a run: keep the bytes for the next one. A
        // character cut off at the end leaves the run open the same way.
        if self.run_bytes > 0 && !self.overflow {
            self.carry.extend_from_slice(&buf[start..pos]);
        }
        pos
    }

    fn scan_wide<const BIG_ENDIAN: bool>(&mut self, buf: &[u8]) -> usize {
        let max_run = self.limits.max_run_bytes;
        let len = buf.len();
        let mut pos = 0usize;
        let bmp_names = self.bmp_names;
        while pos + 1 < len {
            let unit = read_unit::<BIG_ENDIAN>(buf, pos);
            if unit < 0x80 {
                if NAME_ASCII[usize::from(unit as u8)] {
                    self.run_bytes += 2;
                    if !self.overflow {
                        self.carry.push(unit as u8);
                        if self.carry.len() > max_run {
                            self.overflow = true;
                            self.oversize += 1;
                            self.carry.clear();
                        }
                    }
                } else if self.run_bytes > 0 {
                    self.finish_wide_run();
                }
                pos += 2;
                continue;
            }
            if (0xD800..0xDC00).contains(&unit) {
                if pos + 3 >= len {
                    break;
                }
                let low = read_unit::<BIG_ENDIAN>(buf, pos + 2);
                if !(0xDC00..0xE000).contains(&low) {
                    if self.run_bytes > 0 {
                        self.finish_wide_run();
                    }
                    pos += 2;
                    continue;
                }
                let scalar =
                    0x1_0000 + ((u32::from(unit) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
                match char::from_u32(scalar) {
                    Some(character) if is_name_char(character) => {
                        self.run_bytes += 4;
                        if !self.overflow {
                            let mut encoded = [0u8; 4];
                            self.carry
                                .extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
                            if self.carry.len() > max_run {
                                self.overflow = true;
                                self.oversize += 1;
                                self.carry.clear();
                            }
                        }
                    }
                    _ => {
                        if self.run_bytes > 0 {
                            self.finish_wide_run();
                        }
                    }
                }
                pos += 4;
                continue;
            }
            let is_name = bmp_names[usize::from(unit >> 6)] & (1u64 << (unit & 63)) != 0;
            if is_name {
                let character =
                    char::from_u32(u32::from(unit)).expect("BMP name table excludes surrogates");
                self.run_bytes += 2;
                if !self.overflow {
                    let mut encoded = [0u8; 4];
                    self.carry
                        .extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
                    if self.carry.len() > max_run {
                        self.overflow = true;
                        self.oversize += 1;
                        self.carry.clear();
                    }
                }
            } else if self.run_bytes > 0 {
                self.finish_wide_run();
            }
            pos += 2;
        }
        pos
    }

    /// Closes the run that ends at `end`, whose bytes are `buf[start..end]` or
    /// the carry followed by those bytes.
    #[inline]
    fn end_narrow_run(&mut self, buf: &[u8], start: usize, end: usize) {
        if self.carry.is_empty() {
            self.close(&buf[start..end]);
        } else {
            let mut joined = std::mem::take(&mut self.carry);
            joined.extend_from_slice(&buf[start..end]);
            self.close(&joined);
            joined.clear();
            self.carry = joined;
        }
        self.carry.clear();
        self.run_bytes = 0;
        self.overflow = false;
    }

    fn finish_wide_run(&mut self) {
        let carry = std::mem::take(&mut self.carry);
        self.close(&carry);
        self.carry = carry;
        self.carry.clear();
        self.run_bytes = 0;
        self.overflow = false;
    }

    /// Classifies one finished run.
    fn close(&mut self, bytes: &[u8]) {
        if self.overflow || bytes.len() > self.limits.max_run_bytes {
            // An overlong run was already counted where its bytes were
            // released; a run that grew past the bound by another route is
            // counted here.
            if !self.overflow {
                self.oversize += 1;
            }
            return;
        }
        if bytes.len() < self.limits.min_len {
            self.excluded_short += 1;
            return;
        }
        // Every byte of a run came from a decoded character, so this holds.
        let Ok(text) = std::str::from_utf8(bytes) else {
            self.rejected += 1;
            return;
        };
        if !acceptable(text, &self.limits) || !candidate_shape(text) {
            self.rejected += 1;
            return;
        }
        if self.seen.len() >= self.limits.dedupe_window {
            self.seen.clear();
        }
        if !self.seen.insert(text.to_string()) {
            return;
        }
        self.out.push(Candidate {
            text: text.to_string(),
            origin: Origin::Binary,
            // A run of bytes no parser placed is not a name the document
            // declares and not a value it stores: its function is unknown.
            uses: Use::UNKNOWN,
            context: None,
        });
    }
}

const fn ascii_name_table() -> [bool; 128] {
    let mut table = [false; 128];
    let mut byte = 0u8;
    while byte < 128 {
        table[byte as usize] = matches!(
            byte,
            b'0'..=b'9'
                | b'a'..=b'z'
                | b'A'..=b'Z'
                | b' '
                | b'!'
                | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'+'
                | b','
                | b'-'
                | b'.'
                | b'/'
                | b':'
                | b'@'
                | b'['
                | b'\\'
                | b']'
                | b'_'
                | b'~'
        );
        byte += 1;
    }
    table
}

/// Whether each ASCII byte is a name character, as [`is_name_char`] decides for
/// the same code point. A control byte is never one.
const NAME_ASCII: [bool; 128] = ascii_name_table();

static EMPTY_BMP_TABLE: [u64; 1024] = [0; 1024];

fn bmp_name_table() -> &'static [u64; 1024] {
    static TABLE: OnceLock<[u64; 1024]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u64; 1024];
        for unit in 0..=0xFFFFu32 {
            if let Some(character) = char::from_u32(unit)
                && is_name_char(character)
            {
                table[(unit >> 6) as usize] |= 1u64 << (unit & 63);
            }
        }
        table
    })
}

enum Step {
    Name(usize),
    Break(usize),
    Incomplete,
}

fn step_utf8(buf: &[u8], pos: usize) -> Step {
    let first = buf[pos];
    if first < 0x80 {
        return if NAME_ASCII[usize::from(first)] {
            Step::Name(1)
        } else {
            Step::Break(1)
        };
    }
    match decode_char(&buf[pos..]) {
        Some((character, width)) => {
            if is_name_char(character) {
                Step::Name(width)
            } else {
                Step::Break(width)
            }
        }
        // A byte that starts no character interrupts the run; only a character
        // cut off by the end of the buffer waits for the next one.
        None => {
            if incomplete_utf8(&buf[pos..]) {
                Step::Incomplete
            } else {
                Step::Break(1)
            }
        }
    }
}

#[inline]
fn read_unit<const BIG_ENDIAN: bool>(buf: &[u8], pos: usize) -> u16 {
    let pair = [buf[pos], buf[pos + 1]];
    if BIG_ENDIAN {
        u16::from_be_bytes(pair)
    } else {
        u16::from_le_bytes(pair)
    }
}

fn scan_whole(encoding: Encoding, bytes: &[u8], limits: Limits, out: &mut Extracted) {
    let mut scanner = Scanner::new(Kind::Text(encoding), limits);
    scanner.push(bytes);
    scanner.finish();
    out.candidates.extend(scanner.drain());
    out.oversize += scanner.oversize();
    out.rejected += scanner.rejected();
    out.excluded_short += scanner.excluded_short();
}

/// Whether `text` is a candidate: long enough, printable and not a number.
///
/// A parsed document names its own fields, so the shape rule does not apply
/// here: an element or attribute name of four bytes is real data. [`Scanner`]
/// applies [`candidate_shape`] to bytes it did not parse.
pub fn acceptable(text: &str, limits: &Limits) -> bool {
    text.len() >= limits.min_len
        && is_checked_name(text)
        && !text.bytes().all(|byte| byte.is_ascii_digit())
        && !text.starts_with("0x")
        && !text.starts_with("0X")
}

/// Whether `text` is shaped like a name or a path.
///
/// Two shapes qualify:
///
/// - a relative path, which [`path_shape`] requires to contain a dot or a
///   separator;
/// - an engine identifier: at least six bytes of letters, digits, `_`, `@` and
///   `-`, holding a letter, and either at least twelve bytes or one of `_` and
///   `@`.
///
/// Binary payloads decode into millions of four to eight byte ASCII fragments.
/// None of them is a name, and storing them costs more than every real
/// candidate together, so they are counted and rejected instead. This is the
/// rule a rejected run failed, so it walks the bytes once and allocates
/// nothing.
pub fn candidate_shape(text: &str) -> bool {
    let bytes = text.as_bytes();
    identifier_shape(bytes) || path_shape(bytes)
}

/// Whether `bytes` is shaped like an engine identifier.
fn identifier_shape(bytes: &[u8]) -> bool {
    if bytes.len() < 6 {
        return false;
    }
    let mut alphabetic = false;
    let mut marked = false;
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() {
            alphabetic |= byte.is_ascii_alphabetic();
        } else if matches!(byte, b'_' | b'@') {
            marked = true;
        } else if byte != b'-' {
            return false;
        }
    }
    alphabetic && (bytes.len() >= 12 || marked)
}

/// Whether `bytes` is shaped like a relative path: an ASCII alphanumeric
/// character and a `.`, `/` or `\`, no leading or trailing separator or dot, no
/// `..` component and no URL scheme.
fn path_shape(bytes: &[u8]) -> bool {
    if bytes.len() < 2
        || bytes.starts_with(b"http://")
        || bytes.starts_with(b"https://")
        || matches!(bytes[0], b'/' | b'\\' | b'.')
        || matches!(bytes[bytes.len() - 1], b'/' | b'\\' | b'.')
    {
        return false;
    }
    let mut alphanumeric = false;
    let mut separator = false;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte.is_ascii_alphanumeric() {
            alphanumeric = true;
            continue;
        }
        if !matches!(byte, b'.' | b'/' | b'\\') {
            continue;
        }
        separator = true;
        let dotted = byte == b'.'
            && bytes.get(index + 1) == Some(&b'.')
            && (index == 0 || matches!(bytes[index - 1], b'/' | b'\\'))
            && bytes
                .get(index + 2)
                .is_none_or(|next| matches!(next, b'/' | b'\\'));
        if dotted {
            return false;
        }
    }
    alphanumeric && separator
}

/// A key written as a hexadecimal literal of a namespace's exact width.
///
/// Without a `0x` prefix the containing field must name a hash or key, and an
/// all-digit value is never accepted: it is a number that happens to fit.
pub fn hash_literal(text: &str, field: Option<&str>) -> Option<HashCandidate> {
    let trimmed = text.trim();
    let (body, prefixed) = match trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        Some(rest) => (rest, true),
        None => (trimmed, false),
    };
    if body.is_empty() || !body.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let class = match body.len() {
        16 => Class::Hash64,
        8 => Class::Key32,
        _ => return None,
    };
    if !prefixed {
        let hint = field?.to_ascii_lowercase();
        let named = ["hash", "key", "joaat", "murmur"]
            .iter()
            .any(|needle| hint.contains(needle));
        if !named || body.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
    }
    let value = u64::from_str_radix(body, 16).ok()?;
    let key = class.key(value);
    Some(HashCandidate {
        key,
        method: if prefixed { "hex_literal" } else { "hex_field" },
        field: field.map(str::to_string),
    })
}

fn extract_xml(bytes: &[u8], limits: Limits, out: &mut Extracted) -> bool {
    let (text, _) = decode(bytes);
    let document = match roxmltree::Document::parse(&text) {
        Ok(document) => document,
        Err(err) => {
            out.warnings.push(format!("xml: {err}"));
            return false;
        }
    };
    out.parsed = true;
    let mut collector = Collector::new(limits);
    for node in document.descendants() {
        match node.node_type() {
            roxmltree::NodeType::Element => {
                let tag = node.tag_name();
                collector.push(tag.name(), Origin::Element);
                if let Some(namespace) = tag.namespace()
                    && let Some(prefix) = node.lookup_prefix(namespace)
                    && !prefix.is_empty()
                {
                    collector.push(&format!("{prefix}:{}", tag.name()), Origin::Element);
                }
                for attribute in node.attributes() {
                    collector.push(attribute.name(), Origin::AttributeName);
                    collector.push_text(attribute.value(), Origin::AttributeValue);
                    if let Some(hash) = hash_literal(attribute.value(), Some(attribute.name())) {
                        collector.hash(hash);
                    }
                }
            }
            roxmltree::NodeType::Text => {
                if let Some(text) = node.text() {
                    collector.push_text(text, Origin::Text);
                    if let Some(hash) = hash_literal(text, None) {
                        collector.hash(hash);
                    }
                }
            }
            _ => {}
        }
    }
    collector.finish(out);
    true
}

fn extract_json(bytes: &[u8], limits: Limits, out: &mut Extracted) -> bool {
    let (text, _) = decode(bytes);
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            out.warnings.push(format!("json: {err}"));
            return false;
        }
    };
    walk_document(&value, limits, out);
    true
}

/// TOML and YAML documents are normalised to the same model the JSON walker
/// uses, so every structured format yields keys, values and literals by the
/// same rules. A document that does not parse leaves `parsed` false and the
/// caller scans it instead.
fn extract_toml(bytes: &[u8], limits: Limits, out: &mut Extracted) -> bool {
    let (text, _) = decode(bytes);
    match toml::from_str::<serde_json::Value>(&text) {
        Ok(value) => {
            walk_document(&value, limits, out);
            true
        }
        Err(err) => {
            out.warnings.push(format!("toml: {err}"));
            false
        }
    }
}

fn extract_yaml(bytes: &[u8], limits: Limits, out: &mut Extracted) -> bool {
    let (text, _) = decode(bytes);
    match serde_yaml_ng::from_str::<serde_json::Value>(&text) {
        Ok(value) => {
            walk_document(&value, limits, out);
            true
        }
        Err(err) => {
            out.warnings.push(format!("yaml: {err}"));
            false
        }
    }
}

fn walk_document(value: &serde_json::Value, limits: Limits, out: &mut Extracted) {
    out.parsed = true;
    let mut collector = Collector::new(limits);
    let mut stack = vec![(value, None::<String>)];
    while let Some((value, hint)) = stack.pop() {
        match value {
            serde_json::Value::Object(object) => {
                for (key, child) in object {
                    collector.push(key, Origin::PropertyName);
                    if let Some(hash) = hash_literal(key, None) {
                        collector.hash(hash);
                    }
                    stack.push((child, Some(key.clone())));
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    stack.push((item, hint.clone()));
                }
            }
            serde_json::Value::String(text) => {
                collector.push_text(text, Origin::Value);
                if let Some(hash) = hash_literal(text, hint.as_deref()) {
                    collector.hash(hash);
                }
            }
            serde_json::Value::Number(number) => {
                if let Some(hash) = json_number_hash(number, hint.as_deref()) {
                    collector.hash(hash);
                }
            }
            _ => {}
        }
    }
    collector.finish(out);
}

fn json_number_hash(number: &serde_json::Number, field: Option<&str>) -> Option<HashCandidate> {
    let hint = field?.to_ascii_lowercase();
    let name_ok = ["hash", "key", "joaat", "murmur"]
        .iter()
        .any(|needle| hint.contains(needle));
    if !name_ok {
        return None;
    }
    let value = number.as_u64()?;
    let key = if hint.contains("hash64") || hint.contains("murmur") {
        Key::Hash64(value)
    } else if hint.contains("key32") || hint.contains("joaat") {
        Key::Key32(u32::try_from(value).ok()?)
    } else if value > u64::from(u32::MAX) {
        Key::Hash64(value)
    } else {
        Key::Key32(u32::try_from(value).ok()?)
    };
    Some(HashCandidate {
        key,
        method: "json_number",
        field: Some(hint),
    })
}

#[derive(Debug, Clone, Copy)]
enum LineKind {
    Ini,
    Toml,
    Yaml,
}

fn extract_lines(
    bytes: &[u8],
    kind: LineKind,
    structural: bool,
    limits: Limits,
    out: &mut Extracted,
) {
    let (text, _) = decode(bytes);
    if structural {
        out.parsed = true;
    }
    let mut collector = Collector::new(limits);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || line.starts_with("//")
        {
            continue;
        }
        if let Some(section) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            collector.push_text(section, Origin::Element);
            continue;
        }
        let stripped = line.strip_prefix("- ").unwrap_or(line);
        match split_key_value(stripped, kind) {
            Some((key, value)) => {
                collector.push_text(key, Origin::PropertyName);
                collector.push_text(value, Origin::Value);
                if let Some(hash) = hash_literal(value, Some(key)) {
                    collector.hash(hash);
                }
            }
            None => collector.push_text(stripped, Origin::Value),
        }
    }
    collector.finish(out);
}

fn split_key_value(line: &str, kind: LineKind) -> Option<(&str, &str)> {
    let pair = match kind {
        LineKind::Ini => line.split_once('=').or_else(|| line.split_once(':')),
        LineKind::Toml => line.split_once('=').or_else(|| line.split_once(':')),
        LineKind::Yaml => line.split_once(':'),
    }?;
    let key = pair.0.trim();
    let value = pair.1.trim().trim_matches(['"', '\'']);
    (!key.is_empty()).then_some((key, value))
}

fn extract_delimited(bytes: &[u8], separator: u8, limits: Limits, out: &mut Extracted) {
    let (text, _) = decode(bytes);
    out.parsed = true;
    let mut collector = Collector::new(limits);
    for line in text.lines() {
        for field in split_fields(line, separator) {
            collector.push_text(&field, Origin::Value);
            if let Some(hash) = hash_literal(&field, None) {
                collector.hash(hash);
            }
        }
    }
    collector.finish(out);
}

fn split_fields(line: &str, separator: u8) -> Vec<String> {
    let separator = char::from(separator);
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for character in line.chars() {
        if character == '"' {
            quoted = !quoted;
            current.push(character);
        } else if character == separator && !quoted {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    fields.push(current);
    fields
        .into_iter()
        .map(|field| field.trim().trim_matches('"').to_string())
        .collect()
}

fn extract_rbf0(bytes: &[u8], limits: Limits, out: &mut Extracted) -> bool {
    let cancel = AtomicBool::new(false);
    let document =
        match crate::rbf0::decode_complete(bytes, &crate::rbf0::Limits::default(), &cancel) {
            Ok(document) => document,
            Err(err) => {
                out.warnings.push(format!("rbf0: {err}"));
                return false;
            }
        };
    out.parsed = true;
    let mut collector = Collector::new(limits);
    if document.root_started() {
        walk_rbf0(&document, &document.root, None, &mut collector);
    }
    collector.finish(out);
    true
}

fn walk_rbf0(
    document: &crate::rbf0::Document,
    element: &crate::rbf0::Element,
    parent: Option<NameContext>,
    collector: &mut Collector,
) {
    let owner = document
        .name(element.index)
        .map(|name| NameContext::structure(crate::schema::identifier_hash(name.as_bytes())));
    if let Some(name) = document.name(element.index) {
        collector.push_owned(name, Origin::Field, parent);
    }
    for attribute in &element.attributes {
        if let Some(name) = document.name(attribute.index) {
            collector.push_owned(name, Origin::Field, owner);
        }
        if let Some((text, _)) = attribute.value.text() {
            collector.push_owned_text(text, Origin::AttributeValue, owner);
            if let Some(hash) = hash_literal(text, None) {
                collector.hash(hash);
            }
        }
    }
    for field in element.fields() {
        if let Some(name) = document.name(field.index) {
            collector.push_owned(name, Origin::Field, owner);
        }
        if let Some((text, _)) = field.value.text() {
            collector.push_owned_text(text, Origin::Value, owner);
            if let Some(hash) = hash_literal(text, None) {
                collector.hash(hash);
            }
        }
    }
    for text in element.texts() {
        if let Some((text, _)) = text.text() {
            collector.push_owned_text(text, Origin::Text, owner);
            if let Some(hash) = hash_literal(text, None) {
                collector.hash(hash);
            }
        }
    }
    for child in element.elements() {
        walk_rbf0(document, child, owner, collector);
    }
}

struct Collector {
    limits: Limits,
    seen: HashSet<(String, Option<NameContext>)>,
    candidates: Vec<Candidate>,
    hashes: Vec<HashCandidate>,
    seen_hashes: HashSet<HashCandidate>,
    rejected: u64,
}

impl Collector {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            seen: HashSet::new(),
            candidates: Vec::new(),
            hashes: Vec::new(),
            seen_hashes: HashSet::new(),
            rejected: 0,
        }
    }

    fn push(&mut self, text: &str, origin: Origin) {
        self.push_trimmed(text, origin, None);
    }

    fn push_owned(&mut self, text: &str, origin: Origin, context: Option<NameContext>) {
        self.push_trimmed(text, origin, context);
    }

    fn push_text(&mut self, text: &str, origin: Origin) {
        self.push_text_owned(text, origin, None);
    }

    fn push_owned_text(&mut self, text: &str, origin: Origin, context: Option<NameContext>) {
        self.push_text_owned(text, origin, context);
    }

    fn push_text_owned(&mut self, text: &str, origin: Origin, context: Option<NameContext>) {
        let trimmed = text.trim();
        self.push_trimmed(trimmed, origin, context);
        if trimmed.split_whitespace().count() > 1 {
            for token in trimmed.split_whitespace() {
                self.push_trimmed(token, origin, context);
            }
        }
    }

    fn push_trimmed(&mut self, text: &str, origin: Origin, context: Option<NameContext>) {
        if !acceptable(text, &self.limits) {
            // A parsed document's names are data, not scanned runs, so a name
            // that is too short is still a rejection rather than an exclusion
            // by length.
            self.rejected += 1;
            return;
        }
        if !self.seen.insert((text.to_string(), context)) {
            return;
        }
        self.candidates.push(Candidate {
            text: text.to_string(),
            origin,
            uses: origin.uses(),
            context,
        });
    }

    fn hash(&mut self, hash: HashCandidate) {
        if self.seen_hashes.insert(hash.clone()) {
            self.hashes.push(hash);
        }
    }

    fn finish(self, out: &mut Extracted) {
        out.rejected += self.rejected;
        out.candidates = self.candidates;
        out.hashes = self.hashes;
    }
}

/// Decodes a whole payload. A UTF-16 byte-order mark decides the encoding;
/// without one, NUL bytes on one side of each pair are the evidence.
pub fn decode(bytes: &[u8]) -> (String, Encoding) {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return (String::from_utf8_lossy(rest).into_owned(), Encoding::Utf8);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return (decode_utf16(rest, false), Encoding::Utf16Le);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return (decode_utf16(rest, true), Encoding::Utf16Be);
    }
    match utf16_guess(bytes) {
        Some(Encoding::Utf16Le) => (decode_utf16(bytes, false), Encoding::Utf16Le),
        Some(Encoding::Utf16Be) => (decode_utf16(bytes, true), Encoding::Utf16Be),
        _ => (String::from_utf8_lossy(bytes).into_owned(), Encoding::Utf8),
    }
}

fn decode_utf16(bytes: &[u8], big_endian: bool) -> String {
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs
        .iter()
        .map(|pair| {
            if big_endian {
                u16::from_be_bytes(*pair)
            } else {
                u16::from_le_bytes(*pair)
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

fn utf16_guess(bytes: &[u8]) -> Option<Encoding> {
    if bytes.len() < 8 {
        return None;
    }
    let sample = &bytes[..bytes.len().min(4096)];
    let (pairs, _) = sample.as_chunks::<2>();
    let mut zero_odd = 0usize;
    let mut zero_even = 0usize;
    for pair in pairs {
        if pair[0] == 0 {
            zero_even += 1;
        }
        if pair[1] == 0 {
            zero_odd += 1;
        }
    }
    let pair_count = pairs.len();
    let odd = zero_odd * 10 > pair_count * 3;
    let even = zero_even * 10 > pair_count * 3;
    match (odd, even) {
        (true, false) => Some(Encoding::Utf16Le),
        (false, true) => Some(Encoding::Utf16Be),
        _ => None,
    }
}

fn looks_textual(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    let sample = &bytes[..bytes.len().min(4096)];
    if matches!(
        utf16_guess(sample),
        Some(Encoding::Utf16Le | Encoding::Utf16Be)
    ) {
        return true;
    }
    let control = sample
        .iter()
        .filter(|&&byte| byte < 0x09 || (byte > 0x0D && byte < 0x20 && byte != 0x1B))
        .count();
    control * 100 < sample.len()
}

fn decode_char(bytes: &[u8]) -> Option<(char, usize)> {
    let first = *bytes.first()?;
    if first < 0x80 {
        let character = char::from(first);
        return (!character.is_control()).then_some((character, 1));
    }
    let len = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return None,
    };
    if bytes.len() < len {
        return None;
    }
    let text = std::str::from_utf8(&bytes[..len]).ok()?;
    let character = text.chars().next()?;
    (!character.is_control()).then_some((character, character.len_utf8()))
}

/// Whether the bytes start a well-formed but incomplete UTF-8 sequence.
fn incomplete_utf8(bytes: &[u8]) -> bool {
    let Some(&first) = bytes.first() else {
        return false;
    };
    let len = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return false,
    };
    if bytes.len() >= len {
        return false;
    }
    bytes[1..].iter().all(|byte| (0x80..=0xBF).contains(byte))
}

fn is_name_char(character: char) -> bool {
    character.is_alphanumeric()
        || matches!(
            character,
            '_' | '-'
                | '.'
                | '/'
                | '\\'
                | ' '
                | ':'
                | '@'
                | '+'
                | '~'
                | '$'
                | '%'
                | '&'
                | '\''
                | '('
                | ')'
                | '['
                | ']'
                | ','
                | '#'
                | '!'
        )
}

#[cfg(test)]
mod tests;
