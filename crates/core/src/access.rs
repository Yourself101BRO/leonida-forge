//! Unified archive access.
//!
//! Every archive operation reads the archive's own table of contents. An
//! unencrypted table is decoded directly. A table the engine processes before
//! reading one is authenticated and decoded with a local executable; without
//! one, the operation fails with an actionable error. No entry is inferred
//! from payload data.
//!
//! An [`Archive`] holds everything one command needs about one archive: the
//! bytes, the decoded native table and its authentication. The executable is
//! resolved once by the caller into an [`ExecutableContext`] and shared
//! through nested traversal; it is opened read only and never executed.

use std::fmt;
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use lforge_binary::Source;
use lforge_binary::pe::ExecutableView;
use lforge_rage9::rpf;
use lforge_rage9::rpf::metadata::provider::RecognizedSource;
use lforge_rage9::rpf::metadata::transform::Algorithm;
use lforge_rage9::rpf::metadata::verify::{
    OpenReport, VerifyOutcome, VerifyReport, open_authenticated,
};
use lforge_rage9::rpf::metadata::{
    Companion, CompanionStatus, Entry as NativeEntry, Error, Metadata, Payload, Stored,
};
use lforge_rage9::rpf::names::{
    Builtin, Key, Lut, MountPrefix, NameFileKind, Resolver, StringTable, Types, name_file_kind,
};

use crate::resource::{EntryId, ResourcePath};

/// The system/graphics split a resource row's page map declares.
pub use lforge_rage9::rpf::resource::PageSplit;

/// Why a declared resource split could not be produced.
///
/// The two causes are not interchangeable. A malformed page map is a fault of
/// one row, so a caller that loads many rows can report that row and continue.
/// An unreadable chunk table is a fault of the archive's metadata, which no row
/// can work around.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitProblem {
    /// The archive's row metadata could not be read.
    Metadata(String),
    /// The row's own page data is inconsistent.
    Row(String),
}

impl fmt::Display for SplitProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SplitProblem::Metadata(reason) => {
                write!(formatter, "the row metadata could not be read: {reason}")
            }
            SplitProblem::Row(reason) => write!(formatter, "{reason}"),
        }
    }
}

/// The largest table-of-contents area the RPF9 format can declare. The
/// length field is a `u32`, so this is a representation bound, not a policy
/// limit.
pub const MAX_METADATA: u64 = u32::MAX as u64;
/// Bytes copied per step while spooling a nested archive.
const COPY_BUFFER: usize = 1024 * 1024;

/// A chunk stored with this method is a zlib stream, so the entry is not
/// contiguous.
const ZLIB_METHOD: u8 = 3;

/// Why an archive could not be accessed at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessError {
    /// The archive could not be opened or is not a readable RPF9 archive.
    Archive(String),
    /// The supplied executable cannot be used for a table that needs one.
    Executable(String),
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccessError::Archive(reason) => f.write_str(reason),
            AccessError::Executable(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for AccessError {}

/// A local executable, opened once and shared for the whole invocation.
///
/// Only the static metadata it carries is read. The file is never modified and
/// never executed.
#[derive(Debug)]
pub struct ExecutableContext {
    path: PathBuf,
    view: ExecutableView,
}

impl ExecutableContext {
    pub fn open(path: &Path) -> Result<Self, AccessError> {
        let view = ExecutableView::open(path).map_err(|err| {
            AccessError::Executable(format!("cannot read {}: {err}", path.display()))
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            view,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn view(&self) -> &ExecutableView {
        &self.view
    }
}

/// How the native table of contents was obtained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authentication {
    /// The archive has no processing pass, so its stored metadata is the table
    /// the engine reads.
    NotApplicable,
    /// The signature verified and the processing steps decoded the metadata.
    Authenticated(VerifyReport),
}

impl Authentication {
    pub fn status(&self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::Authenticated(_) => "authenticated",
        }
    }

    pub fn report(&self) -> Option<&VerifyReport> {
        match self {
            Self::NotApplicable => None,
            Self::Authenticated(report) => Some(report),
        }
    }
}

/// An opened archive and the native table of contents the engine would read.
pub struct Opened {
    pub source: Source,
    pub metadata: Metadata,
    pub authentication: Authentication,
    /// Present when the executable authenticated the metadata; it can build
    /// payload-transform blocks.
    pub stream: Option<RecognizedSource>,
}

/// One name table that was read, and what became of it.
#[derive(Debug, Clone)]
pub struct NameTableSource {
    pub path: PathBuf,
    pub kind: &'static str,
    pub namespace: Option<&'static str>,
    pub entries: usize,
    pub verified: usize,
    pub added: usize,
}

/// The local name tables of one archive and the built-in ones. A local table
/// is an explicit name file, or `<archive>.names.txt` next to the archive when
/// none is given.
///
/// A metadata name file declares its own hash domain and is not an archive name
/// table, so it is kept apart in [`NameTables::schema`] and never merged into
/// [`NameTables::table`]. The built-in table stays in its own immutable indexed
/// form: resolving a local table queries it through its key index instead of
/// copying a million entries into every archive's table.
#[derive(Debug, Clone)]
pub struct NameTables {
    /// The local entries, in the order the files supplied them.
    pub table: StringTable,
    /// Entries `table` holds from the local files.
    pub local: usize,
    pub sources: Vec<NameTableSource>,
    pub sidecar: bool,
    /// The built-in tables, read from the running executable the first time a
    /// caller needs a name the local table does not supply. A command that
    /// never resolves an archive name does not pay for the table.
    builtin: std::sync::OnceLock<&'static Builtin>,
    /// Metadata name files read from the same arguments, in the order given.
    pub schema: Vec<(PathBuf, lforge_rage9::schema::Catalog)>,
}

impl NameTables {
    /// The built-in tables, read once when first needed.
    pub fn builtin(&self) -> &'static Builtin {
        self.builtin.get_or_init(Builtin::shared)
    }

    /// Whether [`NameTables::builtin`] has been called on this value. It says
    /// nothing about another value in the same process.
    pub fn builtin_initialized(&self) -> bool {
        self.builtin.get().is_some()
    }

    /// Every name both tables apply, local first, as a metadata name catalog.
    ///
    /// The local table is indexed into owned candidates, because it is small
    /// and belongs to this archive. The built-in tables are read through one
    /// index of the process, built the first time a catalog needs it and shared
    /// after that, so opening another document does not re-index a million
    /// names or copy their text.
    pub fn catalog(&self) -> lforge_rage9::schema::Catalog {
        let builtin = self.builtin();
        let mut catalog = lforge_rage9::schema::Catalog::from_table(&self.table);
        catalog.merge(lforge_rage9::schema::Catalog::from_derived(builtin_names(
            builtin,
        )));
        catalog
    }
}

/// The identifier index over the shared built-in tables, built once per
/// process.
///
/// The pairing of a table and an index is what a derived layer reads, so the
/// index is stored with the table it was built from. Every caller reaches the
/// tables through [`Builtin::shared`], so there is one pair.
fn builtin_names(builtin: &'static Builtin) -> lforge_rage9::schema::DerivedNames {
    static INDEX: OnceLock<(&'static StringTable, lforge_rage9::schema::NameIndex)> =
        OnceLock::new();
    let table = builtin.table();
    let (indexed, index) =
        INDEX.get_or_init(|| (table, lforge_rage9::schema::NameIndex::build(table)));
    debug_assert!(
        std::ptr::eq(*indexed, table),
        "the built-in index belongs to one table"
    );
    lforge_rage9::schema::DerivedNames::new(indexed, index)
}

fn sidecar_path(archive: &Path) -> PathBuf {
    let mut name = archive.file_name().unwrap_or_default().to_os_string();
    name.push(".names.txt");
    archive.with_file_name(name)
}

fn name_file(path: &Path) -> Result<NameFileKind, String> {
    let file =
        fs::File::open(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    name_file_kind(BufReader::new(file))
        .map_err(|err| format!("cannot read {}: {err}", path.display()))
}

/// Reads the local tables and takes the shared built-in tables. The table next
/// to an archive must be a `.names.txt` candidate table; a LUT there is refused.
/// The local entries stay separate from the built-in ones; resolution queries
/// the built-in index instead of building a merged table.
pub fn load_name_tables(archive: &Path, files: &[PathBuf]) -> Result<NameTables, String> {
    load_name_tables_mode(archive, files, false)
}

/// Reads the local tables and also accepts metadata name files. This is for
/// the debug name commands; regular archive and desktop paths reject a
/// metadata name file rather than validating and ignoring it.
pub fn load_name_tables_with_schema(
    archive: &Path,
    files: &[PathBuf],
) -> Result<NameTables, String> {
    load_name_tables_mode(archive, files, true)
}

fn load_name_tables_mode(
    archive: &Path,
    files: &[PathBuf],
    allow_schema: bool,
) -> Result<NameTables, String> {
    let (paths, sidecar) = if files.is_empty() {
        let path = sidecar_path(archive);
        if path.is_file() {
            (vec![path], true)
        } else {
            (Vec::new(), false)
        }
    } else {
        (files.to_vec(), false)
    };
    let mut table = StringTable::default();
    let mut sources = Vec::new();
    let mut schema = Vec::new();
    for path in paths {
        match name_file(&path)? {
            NameFileKind::Catalog => {
                if !allow_schema {
                    return Err(format!(
                        "{} is a metadata name file; only the debug name commands read it",
                        path.display()
                    ));
                }
                let catalog = lforge_rage9::schema::Catalog::read(&path)
                    .map_err(|err| format!("{}: {err}", path.display()))?;
                let verified = catalog
                    .status_counts()
                    .get(&lforge_rage9::schema::Status::Verified)
                    .copied()
                    .unwrap_or(0);
                sources.push(NameTableSource {
                    path: path.clone(),
                    kind: "schema_names",
                    namespace: Some("metadata32"),
                    entries: catalog.candidates(),
                    verified,
                    // Nothing is merged into the archive name table.
                    added: 0,
                });
                schema.push((path, catalog));
            }
            NameFileKind::Lut => {
                if sidecar {
                    return Err(format!(
                        "{} is a LUT; a LUT is only read from the built-in tables and from beside \
                         the executable, and the table next to an archive is a .names.txt name table",
                        path.display()
                    ));
                }
                let lut = Lut::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
                let entries = lut.entries().len();
                let verified = lut.verified();
                let namespace = Some(lut.namespace().namespace());
                let added = table.merge_lut(&lut);
                sources.push(NameTableSource {
                    path,
                    kind: "lut",
                    namespace,
                    entries,
                    verified,
                    added,
                });
            }
            NameFileKind::Table => {
                let part = StringTable::read(&path)
                    .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
                let entries = part.entries().len();
                let added = table.merge(part);
                sources.push(NameTableSource {
                    path,
                    kind: "names_txt",
                    namespace: None,
                    entries,
                    verified: 0,
                    added,
                });
            }
        }
    }
    let local = table.entries().len();
    Ok(NameTables {
        table,
        local,
        sources,
        sidecar,
        builtin: std::sync::OnceLock::new(),
        schema,
    })
}

/// How an entry's contents can be read. This reports storage and the framing
/// that was validated, not a decode that was not attempted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentsState {
    /// `None` when the storage is supported but decoding was not attempted.
    pub readable: Option<bool>,
    /// `stored`, `validated`, `transform_available`, `transform_key_missing`,
    /// `unsupported_transform`, `unsupported_compression`, `alternate_source`
    /// or `malformed`.
    pub state: &'static str,
    pub reason: Option<String>,
}

/// Computes the readability state of an entry against its read sources.
pub fn contents_state(
    entry: &NativeEntry,
    source: &Source,
    alternates: &[Option<Source>],
    stream: Option<&RecognizedSource>,
) -> ContentsState {
    let state =
        |readable: Option<bool>, state: &'static str, reason: Option<String>| ContentsState {
            readable,
            state,
            reason,
        };
    // A field that did not parse takes precedence: nothing downstream is
    // trustworthy.
    let malformed = [
        entry.location.as_ref().err(),
        entry.chunks.as_ref().err(),
        entry.payload_transform.as_ref().err(),
        entry.read_source.as_ref().err(),
    ]
    .into_iter()
    .flatten()
    .next();
    if let Some(reason) = malformed {
        return state(Some(false), "malformed", Some(reason.clone()));
    }
    match entry.payload(source, alternates) {
        Ok(_) if entry.raw_source(source, alternates).is_ok() => state(Some(true), "stored", None),
        // The payload was opened and its chunk table validated, but no chunk
        // was decoded. A corrupt zlib stream still fails extraction.
        Ok(_) => state(Some(true), "validated", None),
        Err(Error::Encoded { .. }) if matches!(entry.payload_transform, Ok(true)) => {
            transform_state(entry, stream)
        }
        Err(Error::Encoded { encoding, .. }) => state(
            Some(false),
            "unsupported_transform",
            Some(format!("stored {encoding}")),
        ),
        Err(Error::Undecodable { reason, .. }) => {
            state(Some(false), "unsupported_compression", Some(reason))
        }
        Err(Error::ReadSource { index, .. }) => state(
            Some(false),
            "alternate_source",
            Some(format!("alternate read source {index} is not available")),
        ),
        Err(err) => state(Some(false), "malformed", Some(err.to_string())),
    }
}

/// The transform's storage is supported when the algorithm is known and the
/// executable has a key state for the descriptor. Decoding is not attempted
/// here, so `readable` is `None` rather than `true`.
fn transform_state(entry: &NativeEntry, stream: Option<&RecognizedSource>) -> ContentsState {
    let cipher = match &entry.payload_cipher {
        Ok(Some(cipher)) => cipher,
        Ok(None) => {
            return ContentsState {
                readable: Some(false),
                state: "unsupported_transform",
                reason: Some("the transform has no cipher descriptor".to_string()),
            };
        }
        Err(reason) => {
            return ContentsState {
                readable: Some(false),
                state: "unsupported_transform",
                reason: Some(format!("malformed cipher descriptor: {reason}")),
            };
        }
    };
    match Algorithm::of(cipher.kind) {
        Ok(Algorithm::Untraced(0x11)) => {}
        Ok(_) => {
            return ContentsState {
                readable: Some(false),
                state: "unsupported_transform",
                reason: Some(format!(
                    "cipher type {:#x} selects an algorithm this build does not decode",
                    cipher.kind
                )),
            };
        }
        Err(reason) => {
            return ContentsState {
                readable: Some(false),
                state: "unsupported_transform",
                reason: Some(reason.to_string()),
            };
        }
    }
    let Some(stream) = stream else {
        return ContentsState {
            readable: Some(false),
            state: "transform_key_missing",
            reason: Some(
                "stored behind the payload transform; no executable key state is available"
                    .to_string(),
            ),
        };
    };
    if stream.stream_blocks(cipher.key_id).is_empty() {
        return ContentsState {
            readable: Some(false),
            state: "transform_key_missing",
            reason: Some(
                "stored behind the payload transform; the executable has no key state for this key identifier"
                    .to_string(),
            ),
        };
    }
    ContentsState {
        readable: None,
        state: "transform_available",
        reason: Some(
            "stored behind the payload transform; the executable key state is available and decoding was not attempted"
                .to_string(),
        ),
    }
}

/// Builds the streaming payload of a row behind the payload transform. The
/// transform is verified against the first zlib chunk from a bounded prefix;
/// the returned payload transforms and decompresses on read.
pub fn transformed_payload(
    entry: &NativeEntry,
    source: &Source,
    alternates: &Alternates,
    stream: &RecognizedSource,
) -> Result<Payload, String> {
    let transform = stream
        .stream_transform(entry, source, alternates.sources())
        .map_err(|err| format!("row {}: {err}", entry.row))?;
    entry
        .transformed_payload(source, alternates.sources(), transform)
        .map_err(|err| format!("row {}: {err}", entry.row))
}

/// Whether the entry's stored bytes can be read as they are, and why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawState {
    Available { size: u64 },
    Unavailable { reason: String },
}

/// What a walk may spend on nested archives.
///
/// The default is no practical byte budget. `u64::MAX` is the representation
/// bound of the counter, not a policy ceiling; callers may still pass a smaller
/// explicit budget.
#[derive(Debug, Clone, Copy)]
pub struct NestedLimits {
    /// The largest archive one row may store.
    pub max_nested_bytes: u64,
    /// The most spooled bytes one run may borrow.
    pub max_spool_bytes: u64,
    /// The bytes this run has spooled so far.
    pub spooled: u64,
}

impl Default for NestedLimits {
    fn default() -> Self {
        Self {
            max_nested_bytes: u64::MAX,
            max_spool_bytes: u64::MAX,
            spooled: 0,
        }
    }
}

/// Why an entry that should hold an archive could not be opened as one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedError {
    /// The row could not be read as an archive. The message names the entry.
    Failed(String),
    /// Opening it needs more temporary storage than the run may use.
    SpoolBudget { size: u64 },
}

impl fmt::Display for NestedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NestedError::Failed(reason) => f.write_str(reason),
            NestedError::SpoolBudget { size } => write!(
                f,
                "opening this archive needs {size} more spooled bytes than the run may use"
            ),
        }
    }
}

impl NestedError {
    pub fn message(&self) -> String {
        self.to_string()
    }
}

/// The archive-relative range of an entry whose chunks are all copies, so its
/// bytes can be read where they lie. `None` when any chunk is compressed,
/// padded or shorter than it is stored, and for storage that is not a sequence
/// of chunks.
pub fn contiguous(entry: &NativeEntry) -> Option<(u64, u64)> {
    if matches!(entry.payload_transform, Ok(true)) {
        return None;
    }
    let location = match &entry.location {
        Ok(Some(location)) => *location,
        _ => return None,
    };
    if location.mode != 0 {
        return None;
    }
    let table = match &entry.chunks {
        Ok(Some(table)) => table,
        _ => return None,
    };
    let mut stored = 0u64;
    let mut logical = 0u64;
    for chunk in &table.chunks {
        if chunk.method == ZLIB_METHOD
            || chunk.padding != 0
            || chunk.stored_len != chunk.logical_len
        {
            return None;
        }
        stored = stored.checked_add(u64::from(chunk.stored_len))?;
        logical = logical.checked_add(u64::from(chunk.logical_len))?;
    }
    if logical != location.logical_len {
        return None;
    }
    // Encoding 2 always starts its chunks after a 16-byte prefix. Encoding 4
    // stores the same prefix for resource-page payloads and none otherwise, so
    // the prefix length depends on the entry's stored size.
    let prefix = table.stored_prefix(location.stored_len).ok()?;
    Some((location.payload_offset.checked_add(prefix)?, stored))
}

/// The bytes a native entry holds, as a source of their own. Written where
/// they lie when they are contiguous, and spooled through temporary storage
/// otherwise. Returns the spooled bytes it borrowed.
pub fn nested_source(
    entry: &NativeEntry,
    opened: &Opened,
    alternates: &[Option<Source>],
    limits: NestedLimits,
    cancel: &AtomicBool,
) -> Result<(Source, u64), NestedError> {
    let failed = NestedError::Failed;
    if let Some((offset, len)) = contiguous(entry) {
        return opened
            .source
            .slice(offset, len)
            .map(|source| (source, 0))
            .map_err(|err| failed(format!("row {}: {err}", entry.row)));
    }
    if let Ok(source) = entry.raw_source(&opened.source, alternates) {
        return Ok((source, 0));
    }
    let mut payload = entry
        .payload(&opened.source, alternates)
        .map_err(|err| failed(format!("row {}: {err}", entry.row)))?;
    let size = payload.len();
    if size > limits.max_nested_bytes {
        return Err(failed(format!(
            "row {} stores an archive of {size} bytes, over the nested-archive limit",
            entry.row
        )));
    }
    if limits.spooled.saturating_add(size) > limits.max_spool_bytes {
        return Err(NestedError::SpoolBudget { size });
    }
    let source = spool_payload(&mut payload, cancel, size)
        .map_err(|err| failed(format!("row {}: {err}", entry.row)))?;
    Ok((source, size))
}

/// Opens the archive `entry` holds, in place when its bytes are stored as they
/// are and through temporary storage otherwise. Returns the spooled bytes it
/// borrowed.
pub fn open_nested(
    entry: &NativeEntry,
    opened: &Opened,
    alternates: &[Option<Source>],
    name: &str,
    limits: NestedLimits,
    executable: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<(Opened, u64), NestedError> {
    let (source, spooled) = nested_source(entry, opened, alternates, limits, cancel)?;
    let nested = open_metadata_at(source, name, MAX_METADATA, executable, cancel)
        .map_err(NestedError::Failed)?;
    Ok((nested, spooled))
}

/// Copies a decoded payload into temporary storage and opens a source over it.
fn spool_payload(payload: &mut Payload, cancel: &AtomicBool, size: u64) -> Result<Source, String> {
    let mut file =
        tempfile::tempfile().map_err(|err| format!("cannot create temporary storage: {err}"))?;
    let mut buffer = vec![0u8; COPY_BUFFER];
    let mut copied = 0u64;
    loop {
        let read = payload
            .read_cancellable(&mut buffer, cancel)
            .map_err(|err| err.to_string())?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|err| format!("cannot write temporary storage: {err}"))?;
        copied += read as u64;
    }
    if copied != size {
        return Err(format!(
            "the payload is {copied} bytes, not the {size} the table declares"
        ));
    }
    source_from_file(file)
}

/// A source over a temporary file, positioned at its start.
fn source_from_file(mut file: fs::File) -> Result<Source, String> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))
        .map_err(|err| err.to_string())?;
    Source::from_file(file).map_err(|err| err.to_string())
}

pub fn raw_state(entry: &NativeEntry, source: &Source, alternates: &[Option<Source>]) -> RawState {
    match entry.raw_source(source, alternates) {
        Ok(view) => RawState::Available { size: view.len() },
        Err(Error::Encoded { encoding, .. }) => RawState::Unavailable {
            reason: format!("stored {encoding}"),
        },
        Err(Error::ReadSource { index, .. }) => RawState::Unavailable {
            reason: format!("alternate read source {index} is not available"),
        },
        Err(err) => RawState::Unavailable {
            reason: err.to_string(),
        },
    }
}

/// Archive discovery limits for directory searches.
#[derive(Debug, Clone, Copy)]
pub struct ScanLimits {
    pub max_depth: usize,
    pub max_archives: usize,
}

impl ScanLimits {
    /// No caller-imposed bound: walk the whole directory tree.
    pub const fn unlimited() -> Self {
        Self {
            max_depth: usize::MAX,
            max_archives: usize::MAX,
        }
    }
}

/// Every `.rpf` file under `root`, sorted, with whether a limit cut the walk
/// short. A file root is returned as it is. Symbolic links are skipped.
pub fn collect_archives(
    root: &Path,
    limits: ScanLimits,
    cancel: &AtomicBool,
) -> Result<(Vec<PathBuf>, bool), String> {
    if root.is_file() {
        return Ok((vec![root.to_path_buf()], false));
    }
    let mut files = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut truncated = false;
    while let Some((directory, depth)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        if depth > limits.max_depth {
            truncated = true;
            continue;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut children: Vec<_> = entries.filter_map(Result::ok).collect();
        children.sort_by_key(|entry| entry.path());
        for entry in children {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_dir() {
                stack.push((path, depth + 1));
            } else if file_type.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("rpf"))
            {
                files.push(path);
                if files.len() >= limits.max_archives {
                    truncated = true;
                    break;
                }
            }
        }
        if files.len() >= limits.max_archives {
            break;
        }
    }
    files.sort();
    Ok((files, truncated))
}

/// Opens `path`, reads the RPF9 header and decodes the native table of
/// contents.
///
/// Unprocessed metadata is decoded directly. Encrypted metadata requires an
/// `executable` and is used only after the signature verifies. Malformed or
/// oversized metadata is rejected. `limit` caps the metadata area read into
/// memory.
pub fn open_metadata(path: &Path, limit: u64, executable: Option<&Path>) -> Result<Opened, String> {
    open_metadata_cancellable(path, limit, executable, &AtomicBool::new(false))
}

/// [`open_metadata`] with a cancellation flag. Cancellation is checked before
/// expensive reads and passed to the authentication path.
pub fn open_metadata_cancellable(
    path: &Path,
    limit: u64,
    executable: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<Opened, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_string());
    }
    let source =
        Source::open(path).map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    open_metadata_at(
        source,
        &path.display().to_string(),
        limit,
        executable,
        cancel,
    )
}

/// [`open_metadata_cancellable`] for a source that is already open, so an
/// archive stored inside another one is read where it lies instead of being
/// copied. `label` names the source in failures.
pub fn open_metadata_at(
    source: Source,
    label: &str,
    limit: u64,
    executable: Option<&Path>,
    cancel: &AtomicBool,
) -> Result<Opened, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_string());
    }
    let mut source = source;
    rpf::read_header(&mut source).map_err(|err| format!("{label}: {err}"))?;
    // The header, and at most the A table, decide whether the stored bytes can
    // be used before all of them are read.
    let probe = Stored::probe(&mut source.clone()).map_err(|err| format!("{label}: {err}"))?;
    if probe.processing.is_none() {
        let metadata = Stored::read(&mut source.clone(), limit)
            .and_then(Stored::decode)
            .map_err(|err| format!("{label}: {err}"))?;
        return Ok(Opened {
            source,
            metadata,
            authentication: Authentication::NotApplicable,
            stream: None,
        });
    }
    let Some(executable) = executable else {
        let reason = probe
            .unsupported()
            .unwrap_or_else(|| "the metadata is processed".to_string());
        return Err(format!(
            "the table of contents of {label} is not read: it is processed and requires --exe: {reason}"
        ));
    };
    let view = ExecutableView::open(executable)
        .map_err(|err| format!("cannot open {}: {err}", executable.display()))?;
    let open: OpenReport = open_authenticated(&mut source.clone(), &view, cancel)
        .map_err(|err| format!("{label}: {err}"))?;
    let report = open.report;
    let Some(authenticated) = open.authenticated else {
        return Err(format!(
            "the table of contents of {label} is not authenticated: {} (stage {})",
            report.outcome, report.stage
        ));
    };
    if report.outcome != VerifyOutcome::MetadataDecodedAuthenticated {
        return Err(format!(
            "the table of contents of {label} is not authenticated: {} (stage {})",
            report.outcome, report.stage
        ));
    }
    Ok(Opened {
        source,
        metadata: authenticated.into_metadata(),
        authentication: Authentication::Authenticated(report),
        stream: open.source,
    })
}

/// Reads the archive's own table of contents.
///
/// An unprocessed table is decoded as stored. A processed table requires the
/// executable that authenticates and decodes it; without one the failure says
/// so, and no entry is guessed.
fn open_native(
    source: &Source,
    label: &str,
    executable: Option<&ExecutableContext>,
    executable_error: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Opened, AccessError> {
    let mut source = source.clone();
    rpf::read_header(&mut source).map_err(|err| AccessError::Archive(format!("{label}: {err}")))?;
    let probe = Stored::probe(&mut source.clone())
        .map_err(|err| AccessError::Archive(format!("{label}: {err}")))?;
    if probe.processing.is_none() {
        let metadata = Stored::read(&mut source.clone(), MAX_METADATA)
            .and_then(Stored::decode)
            .map_err(|err| AccessError::Archive(format!("{label}: {err}")))?;
        return Ok(Opened {
            source,
            metadata,
            authentication: Authentication::NotApplicable,
            stream: None,
        });
    }
    let Some(executable) = executable else {
        if let Some(reason) = executable_error {
            return Err(AccessError::Executable(reason.to_string()));
        }
        let reason = probe
            .unsupported()
            .unwrap_or_else(|| "the metadata is processed".to_string());
        return Err(AccessError::Executable(format!(
            "the table of contents of {label} is processed and requires --exe: {reason}"
        )));
    };
    let open = open_authenticated(&mut source.clone(), executable.view(), cancel)
        .map_err(|err| AccessError::Executable(format!("{label}: {err}")))?;
    let report = open.report.clone();
    let Some(authenticated) = open.authenticated else {
        return Err(AccessError::Executable(format!(
            "the table of contents of {label} is not authenticated: {} (stage {})",
            report.outcome, report.stage
        )));
    };
    if report.outcome != VerifyOutcome::MetadataDecodedAuthenticated {
        return Err(AccessError::Executable(format!(
            "the table of contents of {label} is not authenticated: {} (stage {})",
            report.outcome, report.stage
        )));
    }
    Ok(Opened {
        source,
        metadata: authenticated.into_metadata(),
        authentication: Authentication::Authenticated(report),
        stream: open.source,
    })
}

/// The alternate read sources of an archive, resolved from `B` sub-block 3.
pub struct Alternates {
    pub records: Vec<Companion>,
    pub statuses: Vec<CompanionStatus>,
    sources: Vec<Option<Source>>,
    /// Why sub-block 3 could not be read, if it is malformed.
    pub problem: Option<String>,
}

impl Alternates {
    /// Resolves the companions of `archive`, a file on disk, against its own
    /// directory. The archive is never opened as a companion source.
    pub fn resolve(archive: &Path, metadata: &Metadata) -> Self {
        let list = match metadata.companions() {
            Ok(list) => list,
            Err(err) => {
                return Self {
                    records: Vec::new(),
                    statuses: Vec::new(),
                    sources: Vec::new(),
                    problem: Some(err.to_string()),
                };
            }
        };
        let statuses = list.open(archive);
        let sources = statuses
            .iter()
            .map(|status| status.source().cloned())
            .collect();
        Self {
            records: list.records,
            statuses,
            sources,
            problem: None,
        }
    }

    pub fn sources(&self) -> &[Option<Source>] {
        &self.sources
    }
}

/// What one entry read produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenContent {
    pub bytes: u64,
}

/// One row of an archive's table of contents.
#[derive(Debug, Clone)]
pub struct ArchiveEntry {
    /// The canonical identity component of this entry.
    pub id: EntryId,
    pub type_id: Option<u8>,
    /// The confirmed extension for the type, when this build has one.
    pub extension: Option<String>,
    pub key: Option<Key>,
    pub logical_size: Option<u64>,
    pub stored_size: Option<u64>,
    pub readability: ContentsState,
    /// The native row index. Diagnostic metadata only.
    pub row: Option<u32>,
    native: NativeEntry,
}

impl ArchiveEntry {
    /// The user-facing label of the entry, without the archive path.
    pub fn display(&self) -> String {
        self.id.display()
    }

    /// The stable identity component, without the archive path.
    pub fn identity(&self) -> String {
        self.id.identity()
    }

    /// Whether the payload can be read as it is.
    pub fn readable(&self) -> Option<bool> {
        self.readability.readable
    }

    pub fn is_archive_type(&self) -> bool {
        self.extension
            .as_deref()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("rpf"))
    }
}

/// One opened archive, with its own table of contents.
pub struct Archive {
    source: Source,
    /// The file on disk whose bytes this archive is read from.
    origin: PathBuf,
    label: String,
    /// The canonical path of this archive itself, without an entry.
    pub path: ResourcePath,
    native: Opened,
    alternates: Alternates,
}

/// Everything one access needs besides the archive itself.
pub struct AccessOptions<'a> {
    pub executable: Option<&'a ExecutableContext>,
    /// Why a supplied executable could not be opened.
    pub executable_error: Option<&'a str>,
    pub cancel: &'a AtomicBool,
}

impl Archive {
    /// Opens a file on disk and reads its own table of contents. `path` is the
    /// canonical path of the archive, normally rooted at the file the caller
    /// named.
    pub fn open_file(
        file: &Path,
        path: ResourcePath,
        options: &AccessOptions<'_>,
    ) -> Result<Self, AccessError> {
        let source = Source::open(file).map_err(|err| {
            AccessError::Archive(format!("cannot open {}: {err}", file.display()))
        })?;
        Self::open_source(
            source,
            file.to_path_buf(),
            file.display().to_string(),
            path,
            options,
        )
    }

    fn open_source(
        source: Source,
        origin: PathBuf,
        label: String,
        path: ResourcePath,
        options: &AccessOptions<'_>,
    ) -> Result<Self, AccessError> {
        if options.cancel.load(Ordering::Relaxed) {
            return Err(AccessError::Archive("cancelled".to_string()));
        }
        let opened = open_native(
            &source,
            &label,
            options.executable,
            options.executable_error,
            options.cancel,
        )?;
        let alternates = Alternates::resolve(&origin, &opened.metadata);
        Ok(Self {
            source,
            origin,
            label,
            path,
            native: opened,
            alternates,
        })
    }

    /// The file on disk the bytes come from.
    pub fn origin(&self) -> &Path {
        &self.origin
    }

    /// The name this archive is reported under.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The decoded native table.
    pub fn native(&self) -> &Opened {
        &self.native
    }

    pub fn authentication(&self) -> &Authentication {
        &self.native.authentication
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    pub fn alternates(&self) -> &Alternates {
        &self.alternates
    }

    /// The type IDs and the extension this build establishes for them.
    pub fn extension(&self, type_id: u8, types: &Types) -> Option<String> {
        if let Some(extension) = types.extension(type_id)
            && let Ok(extension) = std::str::from_utf8(extension)
        {
            return Some(extension.to_string());
        }
        crate::registry::native_extension(type_id).map(|native| native.extension.to_string())
    }

    /// Every row of this archive, in row order, named with the local tables
    /// and the built-in LUTs.
    pub fn entries(&self, names: &NameTables) -> Vec<ArchiveEntry> {
        let types = Types::default();
        let entries: Vec<NativeEntry> = self.native.metadata.entries().collect();
        // A local table keeps every one of its entries in the report while the
        // immutable built-in table is queried by key. Neither path copies the
        // built-in names into a merged table.
        let resolved = if names.local == 0 {
            Resolver::indexed(names.builtin().indexed(), &types, MountPrefix::EMPTY)
                .resolve(&entries)
        } else {
            Resolver::layered(
                &names.table,
                names.builtin().indexed(),
                &types,
                MountPrefix::EMPTY,
            )
            .resolve(&entries)
        };
        let by_row: std::collections::HashMap<u32, usize> = resolved
            .rows
            .iter()
            .enumerate()
            .map(|(position, row)| (row.row, position))
            .collect();
        let mut ids: Vec<EntryId> = entries
            .iter()
            .map(|entry| {
                EntryId::from_row(
                    entry,
                    by_row
                        .get(&entry.row)
                        .map(|&position| &resolved.rows[position]),
                    &types,
                )
            })
            .collect();
        crate::resource::assign_occurrences(&mut ids);
        entries
            .into_iter()
            .zip(ids)
            .map(|(entry, id)| {
                let type_id = entry.type_id();
                let readability = contents_state(
                    &entry,
                    &self.source,
                    self.alternates.sources(),
                    self.native.stream.as_ref(),
                );
                let extension = type_id.and_then(|type_id| self.extension(type_id, &types));
                ArchiveEntry {
                    id,
                    type_id,
                    extension,
                    key: crate::resource::stored_key(&entry, &types),
                    logical_size: entry
                        .location
                        .as_ref()
                        .ok()
                        .and_then(|l| l.map(|l| l.logical_len)),
                    stored_size: entry
                        .location
                        .as_ref()
                        .ok()
                        .and_then(|l| l.map(|l| l.stored_len)),
                    readability,
                    row: Some(entry.row),
                    native: entry,
                }
            })
            .collect()
    }

    /// The canonical path of this archive and `entry`.
    pub fn entry_path(&self, entry: &ArchiveEntry) -> ResourcePath {
        self.path.with_entry(entry.id.clone())
    }

    /// The canonical path of an entry entered as another archive.
    pub fn nested_path(&self, entry: &ArchiveEntry) -> ResourcePath {
        self.path.push(entry.id.clone())
    }

    /// The system/graphics split of `entry` when its row is a chunked native
    /// resource. The decoded payload is read once and split through the page
    /// map; callers that also need the bytes should read them separately.
    pub fn resource_split(
        &self,
        entry: &ArchiveEntry,
        cancel: &AtomicBool,
    ) -> Result<rpf::resource::PageSplit, String> {
        self.resource_split_bytes(entry, cancel)
            .map(|(split, _)| split)
    }

    /// Splits the decoded payload and returns the bytes used for the split, so
    /// a caller that also needs the system segment does not decode the entry a
    /// second time.
    pub fn resource_split_bytes(
        &self,
        entry: &ArchiveEntry,
        cancel: &AtomicBool,
    ) -> Result<(rpf::resource::PageSplit, Vec<u8>), String> {
        let mut bytes = Vec::new();
        self.write_entry(entry, &mut bytes, u64::MAX, cancel)?;
        let split = self
            .resource_page_split(entry, &bytes)
            .map_err(|problem| problem.to_string())?
            .ok_or_else(|| {
                let row = entry.row.unwrap_or(0);
                format!("row {row} has no chunk table, so it is not a resource")
            })?;
        Ok((split, bytes))
    }

    /// The system/graphics split declared by an entry's page map, when its row
    /// is a chunked native resource. `Ok(None)` means the row carries no chunk
    /// table, so the payload is not a paged resource.
    ///
    /// The page map is the engine's own boundary. A caller that would
    /// otherwise infer the split from the payload content should prefer this
    /// answer.
    pub fn resource_page_split(
        &self,
        entry: &ArchiveEntry,
        bytes: &[u8],
    ) -> Result<Option<rpf::resource::PageSplit>, SplitProblem> {
        let Some(row) = entry.row else {
            return Ok(None);
        };
        let table = self
            .native
            .metadata
            .chunk_table(row)
            .map_err(|err| SplitProblem::Metadata(format!("row {row}: {err}")))?;
        let Some(table) = table else {
            return Ok(None);
        };
        let mut cursor = std::io::Cursor::new(bytes);
        rpf::resource::page_split(
            &mut cursor,
            bytes.len() as u64,
            &table,
            rpf::RESOURCE_SYSTEM_LIMIT,
        )
        .map(Some)
        .map_err(|err| {
            SplitProblem::Row(format!(
                "row {row} does not split into resource pages: {err}"
            ))
        })
    }

    /// Writes the decoded bytes of `entry` to `writer`, within an optional
    /// caller budget.
    ///
    /// The entry is decoded through the storage its table of contents
    /// declares and, where the executable supplied a key state, through the
    /// payload transform. A storage or transform this build cannot decode
    /// fails explicitly. `None` means the writer streams the complete entry;
    /// the caller owns the output destination.
    pub fn write_entry(
        &self,
        entry: &ArchiveEntry,
        writer: &mut dyn Write,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<WrittenContent, String> {
        self.write_entry_progress(entry, writer, max_bytes, &|_| {}, cancel)
    }

    /// [`Archive::write_entry`] that reports the bytes written so far after
    /// every step. The sink is called on the reading thread, never the caller's
    /// UI thread.
    pub fn write_entry_progress(
        &self,
        entry: &ArchiveEntry,
        writer: &mut dyn Write,
        max_bytes: u64,
        progress: &dyn Fn(u64),
        cancel: &AtomicBool,
    ) -> Result<WrittenContent, String> {
        let native = &entry.native;
        let transformed = matches!(native.payload_transform, Ok(true));
        let mut payload = match native.payload(&self.source, self.alternates.sources()) {
            Ok(payload) => payload,
            Err(err) if transformed => match self.native.stream.as_ref() {
                Some(stream) => {
                    transformed_payload(native, &self.source, &self.alternates, stream)?
                }
                None => {
                    return Err(format!(
                        "the entry cannot be read: {err}; the payload transform requires the executable that authenticated the table of contents"
                    ));
                }
            },
            Err(err) => return Err(err.to_string()),
        };
        if payload.len() > max_bytes {
            return Err(format!(
                "the entry holds {} bytes, more than the {max_bytes} byte output limit",
                payload.len()
            ));
        }
        copy_payload(&mut payload, writer, progress, cancel).map(|bytes| WrittenContent { bytes })
    }

    /// Writes the complete decoded entry, with no caller byte budget.
    pub fn write_entry_unbounded(
        &self,
        entry: &ArchiveEntry,
        writer: &mut dyn Write,
        cancel: &AtomicBool,
    ) -> Result<WrittenContent, String> {
        self.write_entry(entry, writer, u64::MAX, cancel)
    }

    /// Writes the entry's bytes as stored, when the storage keeps them
    /// contiguous, within the same optional caller budget. This is the stored
    /// representation, not the decoded one, and it is available only for a
    /// native entry whose storage supports it.
    pub fn write_raw(
        &self,
        entry: &ArchiveEntry,
        writer: &mut dyn Write,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        self.write_raw_progress(entry, writer, max_bytes, &|_| {}, cancel)
    }

    /// [`Archive::write_raw`] that reports the bytes written so far after every
    /// step.
    pub fn write_raw_progress(
        &self,
        entry: &ArchiveEntry,
        writer: &mut dyn Write,
        max_bytes: u64,
        progress: &dyn Fn(u64),
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        let native = &entry.native;
        let view = native
            .raw_source(&self.source, self.alternates.sources())
            .map_err(|err| err.to_string())?;
        if view.len() > max_bytes {
            return Err(format!(
                "the entry stores {} bytes, more than the {max_bytes} byte output limit",
                view.len()
            ));
        }
        let mut reader = view;
        let mut buffer = vec![0u8; 64 * 1024];
        let mut written = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_string());
            }
            let read = reader
                .read(&mut buffer)
                .map_err(|err| format!("the stored bytes could not be read: {err}"))?;
            if read == 0 {
                break;
            }
            writer
                .write_all(&buffer[..read])
                .map_err(|err| format!("cannot write output: {err}"))?;
            written += read as u64;
            progress(written);
        }
        Ok(written)
    }

    /// Writes the complete stored entry, with no caller byte budget.
    pub fn write_raw_unbounded(
        &self,
        entry: &ArchiveEntry,
        writer: &mut dyn Write,
        cancel: &AtomicBool,
    ) -> Result<u64, String> {
        self.write_raw(entry, writer, u64::MAX, cancel)
    }

    /// Opens an entry that holds another archive. The child archive reads its
    /// own table of contents with the same executable context.
    pub fn open_child(
        &self,
        entry: &ArchiveEntry,
        limits: NestedLimits,
        options: &AccessOptions<'_>,
    ) -> Result<(Archive, u64), NestedError> {
        let failed = NestedError::Failed;
        let path = self.nested_path(entry);
        let label = path.archive_display();
        let (source, spooled) = nested_source(
            &entry.native,
            &self.native,
            self.alternates.sources(),
            limits,
            options.cancel,
        )?;
        let archive = Archive::open_source(source, self.origin.clone(), label, path, options)
            .map_err(|err| failed(err.to_string()))?;
        Ok((archive, spooled))
    }
}

fn copy_payload(
    payload: &mut Payload,
    writer: &mut dyn Write,
    progress: &dyn Fn(u64),
    cancel: &AtomicBool,
) -> Result<u64, String> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        match payload.read_cancellable(&mut buffer, cancel) {
            Ok(0) => break,
            Ok(read) => {
                writer
                    .write_all(&buffer[..read])
                    .map_err(|err| format!("cannot write output: {err}"))?;
                written += read as u64;
                progress(written);
            }
            Err(err) => return Err(format!("the entry could not be decoded: {err}")),
        }
    }
    Ok(written)
}

/// One step of a canonical path, resolved to the entry it names.
pub struct ResolvedStep {
    pub path: ResourcePath,
    pub entry: ArchiveEntry,
}

/// The result of resolving a canonical path.
pub struct Resolved {
    /// The archive the path ended at.
    pub archive: Archive,
    /// The entry the path names, when it names one.
    pub entry: Option<ArchiveEntry>,
    /// The steps taken from the root archive down.
    pub steps: Vec<ResolvedStep>,
}

impl Resolved {
    /// The canonical path of what was resolved.
    pub fn path(&self) -> ResourcePath {
        match &self.entry {
            Some(entry) => self.archive.entry_path(entry),
            None => self.archive.path.clone(),
        }
    }
}

/// Why a canonical path could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// The root file itself could not be opened.
    Root(String),
    /// A component named no entry of the archive at that level.
    Missing { archive: String, component: String },
    /// A component matched more than one entry.
    Ambiguous {
        archive: String,
        component: String,
        candidates: Vec<String>,
    },
    /// An intermediate component named an entry that is not an archive.
    NotAnArchive { archive: String, component: String },
    /// An intermediate archive could not be opened.
    Nested(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::Root(reason) => write!(f, "{reason}"),
            ResolveError::Missing { archive, component } => {
                write!(f, "'{component}' is not an entry of {archive}")
            }
            ResolveError::Ambiguous {
                archive,
                component,
                candidates,
            } => write!(
                f,
                "'{component}' matches {} entries of {archive}: {}. Use a canonical path from `archive ls`",
                candidates.len(),
                candidates.join(", ")
            ),
            ResolveError::NotAnArchive { archive, component } => write!(
                f,
                "'{component}' of {archive} is not an archive, so the path cannot continue into it"
            ),
            ResolveError::Nested(reason) => f.write_str(reason),
        }
    }
}

/// Whether an entry label names `component`. The comparison is case
/// insensitive because archive names may differ only in case.
pub fn matches_component(entry: &ArchiveEntry, component: &str, occurrence: Option<usize>) -> bool {
    if let Some(occurrence) = occurrence
        && entry.id.duplicate != occurrence
        && entry.id.duplicates > 1
    {
        return false;
    }
    let candidates = [
        entry.id.display(),
        entry.id.display_base(),
        entry.id.file_label(),
        entry.id.identity(),
    ];
    // A name may itself end in `~N`; the escaped form and the occurrence marker
    // look the same after unescaping, so the joined form is compared too.
    let joined = occurrence.map(|occurrence| format!("{component}~{occurrence}"));
    candidates.iter().any(|candidate| {
        candidate.eq_ignore_ascii_case(component)
            || joined
                .as_deref()
                .is_some_and(|joined| candidate.eq_ignore_ascii_case(joined))
    })
}

/// Walks `components` from the root file, applying the shared access strategy
/// at every archive. Returns the entry the last component names, or the
/// archive itself when `components` is empty.
pub fn resolve_path(
    root: &Path,
    components: &[(String, Option<usize>)],
    names: &NameTables,
    options: &AccessOptions<'_>,
) -> Result<Resolved, ResolveError> {
    let root_path = ResourcePath::root(canonical_root(root));
    // The canonical path of the root is the file the caller named, so a path
    // this build printed can be passed straight back in.
    let mut archive = Archive::open_file(root, root_path, options)
        .map_err(|err| ResolveError::Root(err.to_string()))?;
    let mut steps = Vec::new();
    let mut last = None;
    for (position, (component, occurrence)) in components.iter().enumerate() {
        if options.cancel.load(Ordering::Relaxed) {
            return Err(ResolveError::Root("cancelled".to_string()));
        }
        let entries = archive.entries(names);
        let found: Vec<ArchiveEntry> = entries
            .into_iter()
            .filter(|entry| matches_component(entry, component, *occurrence))
            .collect();
        let entry = match found.len() {
            0 => {
                return Err(ResolveError::Missing {
                    archive: archive.path.archive_display(),
                    component: component.clone(),
                });
            }
            1 => found.into_iter().next().expect("one entry"),
            _ => {
                return Err(ResolveError::Ambiguous {
                    archive: archive.path.archive_display(),
                    component: component.clone(),
                    candidates: found.iter().map(|entry| entry.display()).collect(),
                });
            }
        };
        let path = archive.entry_path(&entry);
        let is_last = position + 1 == components.len();
        if is_last {
            steps.push(ResolvedStep {
                path,
                entry: entry.clone(),
            });
            last = Some(entry);
            break;
        }
        if !entry.is_archive_type() {
            return Err(ResolveError::NotAnArchive {
                archive: archive.path.archive_display(),
                component: component.clone(),
            });
        }
        let (child, _) = archive
            .open_child(&entry, NestedLimits::default(), options)
            .map_err(|err| ResolveError::Nested(err.to_string()))?;
        steps.push(ResolvedStep {
            path: child.path.clone(),
            entry,
        });
        archive = child;
    }
    Ok(Resolved {
        archive,
        entry: last,
        steps,
    })
}

/// The root component of a canonical path: the file as the caller named it,
/// so a printed path round-trips without hidden state.
pub fn canonical_root(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The extension the engine declares for a type.
pub fn entry_extension(entry: &ArchiveEntry) -> Option<&str> {
    entry.extension.as_deref()
}

/// Why an entry has no confirmed key, for a report.
pub fn entry_limitation(entry: &ArchiveEntry) -> Option<&'static str> {
    entry.id.limitation()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lforge_rage9::rpf::names::hash64;

    fn entry(id: EntryId) -> ArchiveEntry {
        ArchiveEntry {
            id,
            type_id: None,
            extension: None,
            key: None,
            logical_size: None,
            stored_size: None,
            readability: ContentsState {
                readable: Some(true),
                state: "stored",
                reason: None,
            },
            row: None,
            native: NativeEntry {
                row: 0,
                location: Ok(None),
                name_hash: Ok(None),
                name_key: Ok(None),
                chunks: Ok(None),
                payload_transform: Ok(false),
                payload_cipher: Ok(None),
                payload_range: Ok(None),
                read_source: Ok(None),
                payload_end: None,
            },
        }
    }

    #[test]
    fn a_literal_name_ending_in_an_occurrence_like_suffix_resolves() {
        let entry = entry(EntryId::new(
            Some(Key::Hash64(hash64(b"a!b~2"))),
            None,
            Some("a!b~2".to_string()),
        ));
        assert!(matches_component(&entry, "a!b~2", None));
        // The unescaped form loses the distinction; the joined form is tried.
        assert!(matches_component(&entry, "a!b", Some(2)));
    }

    #[test]
    fn a_duplicate_occurrence_selects_exactly_one_entry() {
        let key = Key::Hash64(hash64(b"shared"));
        let mut ids = vec![
            EntryId::new(Some(key), None, Some("shared".to_string())),
            EntryId::new(Some(key), None, Some("shared".to_string())),
        ];
        crate::resource::assign_occurrences(&mut ids);
        let first = entry(ids[0].clone());
        let second = entry(ids[1].clone());
        assert!(matches_component(&first, "shared", Some(1)));
        assert!(!matches_component(&first, "shared", Some(2)));
        assert!(matches_component(&second, "shared", Some(2)));
    }
    /// A metadata name file declares its own domain, so it must never become an
    /// archive name table whose entries are read as paths.
    #[test]
    fn a_metadata_name_file_is_kept_out_of_the_archive_table() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("schema-names.txt");
        std::fs::write(
            &path,
            "# leonida-forge-schema-names: 1\n# domain: metadata32\n\
             0x0C928991\tPosition\tdictionary\n",
        )
        .expect("the name file");
        // `files` is explicit, so the archive path is only a label.
        let tables = load_name_tables_with_schema(std::path::Path::new("none.rpf"), &[path])
            .expect("a name file");
        // The built-in LUTs still merge in; the local part stays empty.
        assert_eq!(tables.local, 0);
        assert_eq!(tables.schema.len(), 1);
        assert_eq!(tables.schema[0].1.len(), 1);
        assert_eq!(tables.sources[0].kind, "schema_names");
        assert_eq!(tables.sources[0].namespace, Some("metadata32"));
    }

    #[test]
    fn a_metadata_name_file_is_refused_on_regular_paths() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("schema-names.txt");
        std::fs::write(
            &path,
            "# leonida-forge-schema-names: 1\n# domain: metadata32\n\
             0x0C928991\tPosition\tdictionary\n",
        )
        .expect("the name file");
        let error = load_name_tables(std::path::Path::new("none.rpf"), &[path])
            .expect_err("a metadata name file is not a regular name table");
        assert!(error.contains("only the debug name commands"), "{error}");
    }

    #[test]
    fn a_name_list_is_still_an_archive_table() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("paths.txt");
        std::fs::write(&path, "data/effects/vfxglassinfo.zmt\n").expect("the name list");
        let tables =
            load_name_tables(std::path::Path::new("none.rpf"), &[path]).expect("a name list");
        assert_eq!(tables.local, 1);
        assert!(tables.schema.is_empty());
    }

    /// A built-in table for tests that need it to name something. The
    /// production table is an artifact beside the executable, so a test
    /// binary without one must supply its own.
    fn fixture_builtin() -> &'static Builtin {
        static FIXTURE: std::sync::OnceLock<&'static Builtin> = std::sync::OnceLock::new();
        FIXTURE.get_or_init(|| {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let name = "Position";
            let key = lforge_rage9::schema::identifier_hash(name.as_bytes());
            std::fs::write(
                dir.path().join("joaat-case-sensitive.lut"),
                format!(
                    "# leonida-forge-lut: 8\n# namespace: metadata32\n\n\
                     0x{key:08X}\t{name}\tidentifier\n"
                ),
            )
            .expect("the fixture table");
            Box::leak(Box::new(Builtin::load_files(None, Some(dir.path()))))
        })
    }

    #[test]
    fn the_builtin_table_is_read_only_when_a_name_is_needed() {
        let tables = load_name_tables(std::path::Path::new("none.rpf"), &[])
            .expect("an archive with no local table");
        assert!(
            !tables.builtin_initialized(),
            "reading the local tables must not read the built-in ones"
        );
        let builtin = tables.builtin();
        assert!(tables.builtin_initialized());
        assert!(
            std::ptr::eq(builtin, Builtin::shared()),
            "every caller reads the one process-wide table"
        );
        assert!(
            std::ptr::eq(builtin, tables.builtin()),
            "the table is read once"
        );
    }

    #[test]
    fn a_metadata_catalog_reads_one_shared_index() {
        let first = load_name_tables(std::path::Path::new("none.rpf"), &[])
            .expect("an archive with no local table");
        let second = load_name_tables(std::path::Path::new("none.rpf"), &[])
            .expect("an archive with no local table");
        first
            .builtin
            .set(fixture_builtin())
            .expect("the lock is free");
        second
            .builtin
            .set(fixture_builtin())
            .expect("the lock is free");
        let left = first.catalog();
        let right = second.catalog();
        assert!(!left.is_empty(), "the built-in tables name something");
        // Both catalogs read the same derived layer, so the second neither
        // indexed the built-in tables nor copied their text.
        assert_eq!(left, right);
        let hash = left.identifiers().next().expect("a named hash");
        assert_eq!(left.lookup(hash).to_vec(), right.lookup(hash).to_vec());
    }
}
