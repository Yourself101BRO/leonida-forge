//! The name mappings the application carries.
//!
//! The three canonical tables are tracked as text shards and compiled at build
//! time into one versioned artifact the distribution ships beside its
//! executables as `builtin.lutbin.zst`. The executable itself carries no name
//! table: the file is an optional runtime resource. Without it, or with a file
//! that is not usable, the built-in table is empty and the application still
//! works — a name resolves only from the evidence that is there.
//!
//! A LUT file with the same name beside the executable is read as well and
//! merged after the built-in records, so a newer table can be dropped in
//! without rebuilding. Nothing is read from beside an archive: the file there
//! is a `<archive>.names.txt` table of candidate paths.
//!
//! The files are named for their algorithm, not for an archive format. Two
//! namespaces share a file only when they share a hash function, because the
//! function is what decides whether a text reproduces a key.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::Class;
use super::builtin_artifact;
use super::builtin_format;
use super::lut::{Lut, LutError};
use super::table::{IndexedTable, StringTable};

/// The LUT files the application carries, in report order.
pub const FILES: [&str; 3] = [
    Class::Hash64.lut_file(),
    Class::Key32.lut_file(),
    Class::Metadata32.lut_file(),
];

/// What became of the shared built-in table file beside the executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactStatus {
    /// No built-in table was read: none is installed there, or the caller
    /// asked for a table without one.
    Missing { path: Option<PathBuf> },
    /// The shared artifact was read and is the built-in table.
    Loaded { path: PathBuf },
    /// An artifact exists there and was refused. The whole file is refused:
    /// nothing of it is trusted, and its names are unavailable.
    Invalid { path: PathBuf, reason: String },
}

impl ArtifactStatus {
    /// A sentence for a diagnostic or status note. `None` when the artifact
    /// loaded or is simply absent; absence is a supported mode, not a fault.
    pub fn problem(&self) -> Option<String> {
        match self {
            ArtifactStatus::Invalid { path, reason } => Some(format!(
                "the built-in name table {} is not usable: {reason}; copy a valid {} beside \
                 the executable or remove it",
                path.display(),
                builtin_artifact::FILE_NAME
            )),
            ArtifactStatus::Missing { .. } | ArtifactStatus::Loaded { .. } => None,
        }
    }
}

/// Why a built-in artifact file could not become the built-in table.
enum ArtifactError {
    /// Nothing is installed at the path.
    Missing,
    /// Something is there and it is not a usable table.
    Invalid(String),
}

/// One LUT and what became of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The file name. The built-in record and a file beside the executable
    /// share it.
    pub file: &'static str,
    /// The file the records were read from. `None` for the built-in record.
    pub path: Option<PathBuf>,
    /// Records in the file.
    pub entries: usize,
    /// Records whose name reproduces their key.
    pub verified: usize,
    /// Records the table kept. The rest were exact duplicates.
    pub added: usize,
    /// Why the file was not used.
    pub problem: Option<String>,
}

/// The built-in table and the text tables of its directory, merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Builtin {
    names: IndexedTable,
    sources: Vec<Source>,
    artifact: ArtifactStatus,
}

impl Default for Builtin {
    fn default() -> Self {
        Self {
            names: IndexedTable::default(),
            sources: Vec::new(),
            artifact: ArtifactStatus::Missing { path: None },
        }
    }
}

impl Builtin {
    /// The built-in table beside the executable, then the text tables of `dir`.
    ///
    /// `None` reads no text tables; the built-in table is always the shared
    /// artifact beside the executable. A missing artifact leaves the built-in
    /// table empty; an unusable one is refused whole and leaves the same empty
    /// table. [`Builtin::artifact`] reports which of the two happened, and the
    /// text tables of `dir` are read either way.
    pub fn load(dir: Option<&Path>) -> Self {
        let artifact = artifact_path();
        Self::load_files(artifact.as_deref(), dir)
    }

    /// One explicit artifact file and one explicit directory of text tables.
    ///
    /// `None` for the artifact reads no built-in table at all; `None` for the
    /// directory reads no text tables. An artifact is never looked for in that
    /// directory: a directory is a caller's own set of text tables, not the
    /// installation's shared file.
    pub fn load_files(artifact: Option<&Path>, dir: Option<&Path>) -> Self {
        let (mut table, mut sources, status) = match artifact {
            None => (
                StringTable::default(),
                Vec::new(),
                ArtifactStatus::Missing { path: None },
            ),
            Some(path) => match read_artifact(path) {
                Ok(decoded) => {
                    let sources: Vec<Source> =
                        decoded.sources.into_iter().map(Source::from_info).collect();
                    (
                        decoded.table,
                        sources,
                        ArtifactStatus::Loaded {
                            path: path.to_path_buf(),
                        },
                    )
                }
                Err(ArtifactError::Missing) => (
                    StringTable::default(),
                    Vec::new(),
                    ArtifactStatus::Missing {
                        path: Some(path.to_path_buf()),
                    },
                ),
                Err(ArtifactError::Invalid(reason)) => {
                    let status = ArtifactStatus::Invalid {
                        path: path.to_path_buf(),
                        reason,
                    };
                    if let Some(problem) = status.problem() {
                        log::warn!("{problem}");
                    }
                    (StringTable::default(), Vec::new(), status)
                }
            },
        };
        if let Some(dir) = dir {
            for file in FILES {
                let path = dir.join(file);
                if path.is_file() {
                    Self::add(
                        &mut table,
                        &mut sources,
                        file,
                        Some(path.clone()),
                        Lut::read(&path),
                    );
                }
            }
        }
        Self {
            names: IndexedTable::new(table),
            sources,
            artifact: status,
        }
    }

    /// [`Builtin::load`] for the directory of the running executable.
    pub fn beside_executable() -> Self {
        Self::load(executable_dir().as_deref())
    }

    /// The tables beside the running executable, built once per process.
    ///
    /// The result is immutable, so one copy is shared by every archive read
    /// instead of rebuilding the million-entry table and its index for each
    /// caller. A caller that needs a different directory uses
    /// [`Builtin::load`].
    pub fn shared() -> &'static Builtin {
        static SHARED: OnceLock<Builtin> = OnceLock::new();
        SHARED.get_or_init(|| {
            let builtin = Self::beside_executable();
            #[cfg(debug_assertions)]
            if std::env::var_os("LF_TRACE_BUILTIN_LUT").is_some() {
                eprintln!("builtin-lut: initialized");
            }
            builtin
        })
    }

    pub fn table(&self) -> &StringTable {
        self.names.table()
    }

    /// The table's declared-key index, for resolving rows without scanning
    /// every name the application carries.
    pub fn indexed(&self) -> &IndexedTable {
        &self.names
    }

    /// Every LUT that was found, the built-in table first.
    pub fn sources(&self) -> &[Source] {
        &self.sources
    }

    /// The LUTs that could not be used.
    pub fn problems(&self) -> impl Iterator<Item = &Source> {
        self.sources
            .iter()
            .filter(|source| source.problem.is_some())
    }

    /// What became of the shared built-in table file.
    pub fn artifact(&self) -> &ArtifactStatus {
        &self.artifact
    }

    pub fn is_empty(&self) -> bool {
        self.table().entries().is_empty()
    }

    fn add(
        table: &mut StringTable,
        sources: &mut Vec<Source>,
        file: &'static str,
        path: Option<PathBuf>,
        lut: Result<Lut, LutError>,
    ) {
        let source = match lut {
            Ok(lut) => Source {
                file,
                path,
                entries: lut.records(),
                verified: lut.verified(),
                added: table.merge_lut(&lut),
                problem: None,
            },
            Err(err) => Source {
                file,
                path,
                entries: 0,
                verified: 0,
                added: 0,
                problem: Some(err.to_string()),
            },
        };
        sources.push(source);
    }
}

impl Source {
    /// The built-in source, from the facts the artifact stored.
    fn from_info(info: builtin_format::SourceInfo) -> Self {
        Self {
            file: FILES
                .get(info.file_index)
                .copied()
                .unwrap_or("unknown built-in table"),
            path: None,
            entries: info.entries,
            verified: info.verified,
            added: info.added,
            problem: None,
        }
    }
}

/// One canonical LUT, as the installation carries it.
///
/// This rebuilds the parsed table for the `debug names audit` command. The
/// runtime resolves names from the merged table instead; it never rebuilds a
/// whole LUT. A missing table and an unusable one are different errors, so an
/// audit can tell an absent collection from a damaged one.
pub fn bundled(file: &str) -> Result<Lut, String> {
    let index = FILES
        .iter()
        .position(|name| *name == file)
        .ok_or_else(|| format!("no bundled table named {file}"))?;
    let path = artifact_path().ok_or_else(|| {
        "the executable directory is unknown, so the built-in name table cannot be located"
            .to_string()
    })?;
    bundled_at(&path, file, index)
}

/// [`bundled`] from one explicit artifact path.
fn bundled_at(path: &Path, file: &str, index: usize) -> Result<Lut, String> {
    let payload = match read_payload(path) {
        Ok(payload) => payload,
        Err(ArtifactError::Missing) => {
            return Err(format!(
                "the built-in name table is not installed: {} does not exist, so the built-in \
                 {file} is absent",
                path.display()
            ));
        }
        Err(ArtifactError::Invalid(reason)) => {
            return Err(format!(
                "the built-in name table {} is not usable: {reason}",
                path.display()
            ));
        }
    };
    builtin_format::decode_source(&payload, index).map_err(|err| {
        format!(
            "the built-in name table {} is not readable: {err}",
            path.display()
        )
    })
}

/// The artifact file the running executable carries, when the directory is known.
fn artifact_path() -> Option<PathBuf> {
    executable_dir().map(|dir| dir.join(builtin_artifact::FILE_NAME))
}

/// Reads one artifact file into the built-in table.
///
/// The payload is validated before it is kept, so a damaged table is refused
/// without a lasting allocation. Only then is the exact LUTBIN byte sequence
/// kept for the process, because the names the table resolves borrow from it.
fn read_artifact(path: &Path) -> Result<builtin_format::Decoded, ArtifactError> {
    let payload = read_payload(path)?;
    builtin_format::validate(&payload)
        .map_err(|err| ArtifactError::Invalid(format!("the table is not readable: {err}")))?;
    let payload: &'static [u8] = Box::leak(payload.into_boxed_slice());
    builtin_format::decode_table(payload)
        .map_err(|err| ArtifactError::Invalid(format!("the table is not readable: {err}")))
}

/// The exact LUTBIN v2 bytes of the artifact at `path`.
fn read_payload(path: &Path) -> Result<Vec<u8>, ArtifactError> {
    let metadata = std::fs::metadata(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ArtifactError::Missing
        } else {
            ArtifactError::Invalid(format!("the file cannot be read: {err}"))
        }
    })?;
    if !metadata.is_file() {
        return Err(ArtifactError::Invalid("the path is not a file".to_string()));
    }
    // A compressed table cannot be larger than the table it holds plus its
    // header: an input past the decoded limit is refused before it is read.
    if metadata.len() > builtin_artifact::DECODED_LIMIT {
        return Err(ArtifactError::Invalid(format!(
            "the file is {} bytes, larger than any built-in name table can be",
            metadata.len()
        )));
    }
    let bytes = std::fs::read(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ArtifactError::Missing
        } else {
            ArtifactError::Invalid(format!("the file cannot be read: {err}"))
        }
    })?;
    builtin_artifact::unpack(&bytes).map_err(ArtifactError::Invalid)
}

/// Generates the distribution artifact from the sharded table sources under
/// `data_root`. This is the same generation the build script runs.
pub fn generate_artifact(data_root: &Path) -> Result<Vec<u8>, String> {
    builtin_artifact::generate(data_root)
}

/// Decodes a container into the exact LUTBIN v2 bytes it holds.
pub fn unpack_artifact(bytes: &[u8]) -> Result<Vec<u8>, String> {
    builtin_artifact::unpack(bytes)
}

/// The directory of the running executable, the one searched for LUT files.
pub fn executable_dir() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.to_path_buf())
}

#[cfg(test)]
mod tests;
