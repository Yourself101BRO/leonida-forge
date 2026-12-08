//! Archive access for export and metadata through `lforge_core::access`.
//!
//! The adapter owns one executable context and a bounded cache of nested
//! archives opened from their canonical resource paths. It is `Send + Sync`
//! so a background export can use it while the explorer stays responsive; the
//! mutex is held only for map operations, never while decoding.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lforge_core::access::{
    self, AccessOptions, Archive, ArchiveEntry, ExecutableContext, NameTables, canonical_root,
    matches_component,
};
use lforge_core::export::{self, ExportError, ExportOptions};
use lforge_core::output::Protected;
use lforge_core::resource::{ResourcePath, split_canonical};

/// Spooled nested-archive bytes kept open, matching the explorer's own cache.
const MAX_KEPT: u64 = 2 * 1024 * 1024 * 1024;
/// Nested archives kept open.
const MAX_KEPT_COUNT: usize = 32;

/// Why a save through the adapter failed.
#[derive(Debug)]
pub enum SaveError {
    /// The canonical path could not be resolved to one entry.
    Unresolved(String),
    /// The archive could not be opened or its table of contents read.
    Archive(String),
    /// The entry could not be written.
    Export(ExportError),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::Unresolved(reason) | SaveError::Archive(reason) => f.write_str(reason),
            SaveError::Export(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for SaveError {}

impl From<ExportError> for SaveError {
    fn from(err: ExportError) -> Self {
        SaveError::Export(err)
    }
}

struct Kept {
    archive: Arc<Archive>,
    spooled: u64,
    used: u64,
}

#[derive(Default)]
struct Archives {
    clock: u64,
    spooled: u64,
    by_key: HashMap<String, Kept>,
}

impl Archives {
    /// Stores `archive`, then evicts the least recently used other archives
    /// until the count and spooled-byte limits hold. The new archive is never
    /// evicted.
    fn insert(&mut self, key: String, archive: Arc<Archive>, spooled: u64) {
        self.clock += 1;
        if let Some(previous) = self.by_key.remove(&key) {
            self.spooled = self.spooled.saturating_sub(previous.spooled);
        }
        self.by_key.insert(
            key.clone(),
            Kept {
                archive,
                spooled,
                used: self.clock,
            },
        );
        self.spooled = self.spooled.saturating_add(spooled);
        while self.by_key.len() > MAX_KEPT_COUNT || self.spooled > MAX_KEPT {
            let Some(oldest) = self
                .by_key
                .iter()
                .filter(|(other, _)| **other != key)
                .min_by_key(|(_, kept)| kept.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(kept) = self.by_key.remove(&oldest) {
                self.spooled = self.spooled.saturating_sub(kept.spooled);
            }
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<Archive>> {
        self.clock += 1;
        let now = self.clock;
        let kept = self.by_key.get_mut(key)?;
        kept.used = now;
        Some(kept.archive.clone())
    }
}

/// One executable context, the name tables and a bounded nested-archive cache.
pub struct CoreAccess {
    executable: Option<ExecutableContext>,
    /// Why the configured executable could not be opened, when it could not.
    executable_error: Option<String>,
    tables: Mutex<HashMap<PathBuf, Arc<NameTables>>>,
    archives: Mutex<Archives>,
}

impl CoreAccess {
    /// Opens the executable once. A file that cannot be opened is reported
    /// only when an archive needs it, as the CLI does.
    pub fn new(executable: Option<PathBuf>) -> Self {
        let (executable, executable_error) = match executable {
            Some(path) => match ExecutableContext::open(&path) {
                Ok(context) => (Some(context), None),
                Err(err) => (None, Some(err.to_string())),
            },
            None => (None, None),
        };
        Self {
            executable,
            executable_error,
            tables: Mutex::new(HashMap::new()),
            archives: Mutex::new(Archives::default()),
        }
    }

    pub fn executable(&self) -> Option<&ExecutableContext> {
        self.executable.as_ref()
    }

    pub fn executable_error(&self) -> Option<&str> {
        self.executable_error.as_deref()
    }

    fn options<'a>(&'a self, cancel: &'a std::sync::atomic::AtomicBool) -> AccessOptions<'a> {
        AccessOptions {
            executable: self.executable.as_ref(),
            executable_error: self.executable_error.as_deref(),
            cancel,
        }
    }

    fn tables(&self, root: &Path) -> Result<Arc<NameTables>, SaveError> {
        if let Some(tables) = self
            .tables
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(root)
        {
            return Ok(Arc::clone(tables));
        }
        let tables = Arc::new(access::load_name_tables(root, &[]).map_err(SaveError::Archive)?);
        self.tables
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(root.to_path_buf(), Arc::clone(&tables));
        Ok(tables)
    }

    /// Resolves `resource` from the archive file `root_file` and saves the
    /// entry it names. `protect` is checked before the payload is read and
    /// again before the destination is moved into place.
    #[allow(clippy::too_many_arguments)]
    pub fn save(
        &self,
        root_file: &Path,
        resource: &ResourcePath,
        dest: &Path,
        options: &ExportOptions,
        protect: Option<&Protected>,
        progress: &dyn Fn(u64),
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<u64, SaveError> {
        let (_, components) = split_canonical(&resource.identity())
            .ok_or_else(|| SaveError::Unresolved("the entry has no canonical path".to_string()))?;
        let mut components = components;
        let entry_component = components
            .pop()
            .ok_or_else(|| SaveError::Unresolved("the path names no entry".to_string()))?;
        let root_path = ResourcePath::root(canonical_root(root_file));
        let access_options = self.options(cancel);
        let mut archive = Arc::new(
            Archive::open_file(root_file, root_path, &access_options)
                .map_err(|err| SaveError::Archive(err.to_string()))?,
        );
        let tables = self.tables(root_file)?;
        for component in components {
            let entry = one_entry(&archive, &tables, &component)?;
            archive = self.child(&archive, &entry, cancel)?;
        }
        let entry = one_entry(&archive, &tables, &entry_component)?;
        export::save_entry(&archive, &entry, dest, options, protect, progress, cancel)
            .map_err(SaveError::Export)
    }

    fn child(
        &self,
        parent: &Arc<Archive>,
        entry: &ArchiveEntry,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Arc<Archive>, SaveError> {
        let key = parent.nested_path(entry).identity();
        if let Some(archive) = self
            .archives
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&key)
        {
            return Ok(archive);
        }
        let spooled = self
            .archives
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .spooled;
        let limits = access::NestedLimits {
            spooled,
            ..access::NestedLimits::default()
        };
        let options = self.options(cancel);
        let (child, spooled) = parent
            .open_child(entry, limits, &options)
            .map_err(|err| SaveError::Archive(err.to_string()))?;
        let child = Arc::new(child);
        self.archives
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(key, Arc::clone(&child), spooled);
        Ok(child)
    }

    /// Decodes the entry `resource` names, as the media view reads it.
    pub fn read(
        &self,
        root_file: &Path,
        resource: &ResourcePath,
        limit: u64,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<u8>, SaveError> {
        let (archive, entry) = self.resolve(root_file, resource, cancel)?;
        let mut bytes = Vec::new();
        archive
            .write_entry(&entry, &mut bytes, limit, cancel)
            .map_err(SaveError::Archive)?;
        Ok(bytes)
    }

    /// Streams the entry `resource` names into an anonymous temporary file and
    /// returns it as a seekable source.
    ///
    /// The copy runs in bounded steps, so memory does not grow with the movie
    /// and a cancelled copy stops where it is. The file is anonymous: closing
    /// it removes it, and nothing is written inside the installation. Its
    /// length is the payload's own, which the container's 32-bit offsets and
    /// the free space on the temporary volume bound; either limit surfaces as
    /// an error rather than a truncated movie.
    pub fn spool(
        &self,
        root_file: &Path,
        resource: &ResourcePath,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<lforge_binary::Source, SaveError> {
        use std::io::{Seek, SeekFrom};

        let (archive, entry) = self.resolve(root_file, resource, cancel)?;
        let mut file = tempfile::tempfile()
            .map_err(|err| SaveError::Archive(format!("cannot create a temporary file: {err}")))?;
        spool_entry(&mut file, &archive, &entry, &|_| {}, cancel)?;
        file.seek(SeekFrom::Start(0))
            .map_err(|err| SaveError::Archive(format!("cannot rewind the spool: {err}")))?;
        lforge_binary::Source::from_file(file)
            .map_err(|err| SaveError::Archive(format!("cannot open the spool: {err}")))
    }

    /// Resolves `resource` to the archive that holds it and the entry it names.
    fn resolve(
        &self,
        root_file: &Path,
        resource: &ResourcePath,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<(Arc<Archive>, ArchiveEntry), SaveError> {
        let (_, components) = split_canonical(&resource.identity())
            .ok_or_else(|| SaveError::Unresolved("the entry has no canonical path".to_string()))?;
        let mut components = components;
        let entry_component = components
            .pop()
            .ok_or_else(|| SaveError::Unresolved("the path names no entry".to_string()))?;
        let root_path = ResourcePath::root(canonical_root(root_file));
        let options = self.options(cancel);
        let mut archive = Arc::new(
            Archive::open_file(root_file, root_path, &options)
                .map_err(|err| SaveError::Archive(err.to_string()))?,
        );
        let tables = self.tables(root_file)?;
        for component in components {
            let entry = one_entry(&archive, &tables, &component)?;
            archive = self.child(&archive, &entry, cancel)?;
        }
        let entry = one_entry(&archive, &tables, &entry_component)?;
        Ok((archive, entry))
    }
}

/// Copies `entry` into `writer` and reports the bytes written after every step.
///
/// The copy is the spool's own step: [`CoreAccess::spool`] passes the temporary
/// file, rewinds it and hands it to the container. Reporting the progress lets a
/// caller observe how far the spool got and cancel it between two reads, and
/// taking any writer lets a test inject short writes and write failures.
fn spool_entry(
    writer: &mut dyn std::io::Write,
    archive: &Archive,
    entry: &ArchiveEntry,
    progress: &dyn Fn(u64),
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<u64, SaveError> {
    use std::io::Write;

    let mut out = std::io::BufWriter::new(writer);
    let written = archive
        .write_entry_progress(entry, &mut out, u64::MAX, progress, cancel)
        .map_err(SaveError::Archive)?;
    out.flush()
        .map_err(|err| SaveError::Archive(format!("cannot finish the spool: {err}")))?;
    Ok(written.bytes)
}

/// The file system path the explorer uses for `resource`, rooted at the
/// archive file the search read.
pub fn browse_path(root_file: &Path, resource: &ResourcePath) -> PathBuf {
    let mut path = root_file.to_path_buf();
    for component in resource.components() {
        path.push(component);
    }
    path
}

fn one_entry(
    archive: &Archive,
    tables: &NameTables,
    component: &(String, Option<usize>),
) -> Result<ArchiveEntry, SaveError> {
    let found: Vec<ArchiveEntry> = archive
        .entries(tables)
        .into_iter()
        .filter(|entry| matches_component(entry, &component.0, component.1))
        .collect();
    match found.len() {
        1 => Ok(found.into_iter().next().expect("one entry")),
        0 => Err(SaveError::Unresolved(format!(
            "'{}' is not an entry of {}",
            component.0,
            archive.path.archive_display()
        ))),
        count => Err(SaveError::Unresolved(format!(
            "'{}' matches {count} entries of {}",
            component.0,
            archive.path.archive_display()
        ))),
    }
}

#[cfg(test)]
mod tests;
