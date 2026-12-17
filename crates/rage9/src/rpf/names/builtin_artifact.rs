//! The shared built-in name artifact and its sharded sources.
//!
//! The three canonical tables are tracked as text shards: one directory per
//! namespace under `data/`, holding `0.lut` to `f.lut`, one file for each
//! leading hexadecimal digit of the canonical key. The build script reads the
//! shards, validates every one of them, encodes the single LUTBIN v2 artifact
//! and wraps its exact bytes in a versioned container compressed with
//! Zstandard level 9. The container is written to `OUT_DIR` and staged beside
//! the executables of the distribution; no executable embeds the table.
//!
//! This module is compiled into the application and into `build.rs`, so the
//! writer and the reader cannot disagree about the layout.
//!
//! # Container
//!
//! ```text
//! magic             8 bytes  "LFLUTPK1"
//! codec             1 byte   2, Zstandard
//! version           1 byte   1
//! reserved          2 bytes  0
//! decoded length    u64      bytes the payload decodes to
//! payload digest    u64      builtin_format::hash_bytes of the payload
//! compressed length u64      bytes after this header
//! payload           compressed LUTBIN v2 bytes
//! ```
//!
//! The payload is the exact LUTBIN v2 byte sequence, unchanged. The digest
//! finds corruption, not tampering. The reader refuses a wrong version, codec
//! or digest, a length that disagrees with its content, trailing bytes, a
//! decoded size outside the supported range and a frame that asks for a
//! window larger than the artifact ever uses.

#![allow(dead_code)] // the writer is compiled into build.rs, the reader into the application

use std::collections::BTreeMap;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};

use super::builtin_format;
use super::keys::{Class, Key};
use super::lut::Lut;

/// The file the distribution carries beside its executables.
pub(crate) const FILE_NAME: &str = "builtin.lutbin.zst";
/// One shard per leading hexadecimal digit of the canonical key.
pub(crate) const SHARD_COUNT: usize = 16;
const MAGIC: [u8; 8] = *b"LFLUTPK1";
const VERSION: u8 = 1;
const CODEC_ZSTD: u8 = 2;
const HEADER_LEN: usize = 36;
/// The largest decoded table the reader allocates: 2 GiB.
pub(crate) const DECODED_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
/// The compression level of the distribution artifact. Changing it changes the
/// container bytes, so it is part of the artifact identity.
const ZSTD_LEVEL: i32 = 9;
/// The window a decoder may ask for. Zstandard level 9 asks for far less.
const WINDOW_LOG_MAX: u32 = 27;

/// The shard file of shard `index`: `0.lut` to `f.lut`.
pub(crate) fn shard_file(index: usize) -> String {
    format!("{index:x}.lut")
}

/// The shard a key belongs to: the most significant hexadecimal digit of its
/// canonical fixed-width spelling, not its first nonzero digit.
pub(crate) fn shard_of(key: Key) -> usize {
    let shift = (key.class().width() - 1) * 4;
    ((key.value() >> shift) & 0xF) as usize
}

/// Encodes the canonical tables into the distribution container.
pub(crate) fn pack(payload: &[u8]) -> Result<Vec<u8>, String> {
    let declared =
        u64::try_from(payload.len()).map_err(|_| "the table does not fit a u64".to_string())?;
    if declared == 0 || declared > DECODED_LIMIT {
        return Err(format!(
            "the encoded table is {declared} bytes, outside the supported 1..={DECODED_LIMIT} range"
        ));
    }
    let compressed = zstd::stream::encode_all(payload, ZSTD_LEVEL)
        .map_err(|err| format!("cannot compress the encoded table: {err}"))?;
    let compressed_len = u64::try_from(compressed.len())
        .map_err(|_| "the compressed table does not fit a u64".to_string())?;
    let mut out = Vec::with_capacity(HEADER_LEN + compressed.len());
    out.extend_from_slice(&MAGIC);
    out.push(CODEC_ZSTD);
    out.push(VERSION);
    out.extend_from_slice(&[0u8; 2]);
    out.extend_from_slice(&declared.to_le_bytes());
    out.extend_from_slice(&builtin_format::hash_bytes(payload).to_le_bytes());
    out.extend_from_slice(&compressed_len.to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Decodes a container into its exact LUTBIN v2 payload.
pub(crate) fn unpack(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < HEADER_LEN {
        return Err("the file is shorter than its header".into());
    }
    if data[0..8] != MAGIC {
        return Err(
            "the file is not a built-in name table container: the magic does not match".into(),
        );
    }
    let codec = data[8];
    let version = data[9];
    if version != VERSION {
        return Err(format!(
            "the container version {version} is not {VERSION}; this build reads version {VERSION} only"
        ));
    }
    if data[10] != 0 || data[11] != 0 {
        return Err("the container reserved bytes are not zero".into());
    }
    if codec != CODEC_ZSTD {
        return Err(format!(
            "the container codec {codec} is not {CODEC_ZSTD} (Zstandard)"
        ));
    }
    let declared = u64::from_le_bytes(data[12..20].try_into().expect("eight bytes"));
    if declared == 0 || declared > DECODED_LIMIT {
        return Err(format!(
            "the container declares {declared} decoded bytes, outside the supported 1..={DECODED_LIMIT} range"
        ));
    }
    let expected = u64::from_le_bytes(data[20..28].try_into().expect("eight bytes"));
    let compressed = u64::from_le_bytes(data[28..36].try_into().expect("eight bytes"));
    let body_len = (data.len() - HEADER_LEN) as u64;
    if compressed != body_len {
        return Err(format!(
            "the container states {compressed} compressed bytes but carries {body_len}"
        ));
    }
    let limit = usize::try_from(declared)
        .map_err(|_| "the declared size does not fit this target".to_string())?;
    let mut decoder = zstd::stream::read::Decoder::with_buffer(&data[HEADER_LEN..])
        .map_err(|err| format!("the compressed table is not readable: {err}"))?;
    decoder
        .window_log_max(WINDOW_LOG_MAX)
        .map_err(|err| format!("the compressed table is not readable: {err}"))?;
    let mut out: Vec<u8> = Vec::with_capacity(limit);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let read = decoder
            .read(&mut chunk)
            .map_err(|err| format!("the compressed table is damaged: {err}"))?;
        if read == 0 {
            break;
        }
        if out.len() + read > limit {
            return Err(format!(
                "the decoded table is longer than the {declared} bytes its header declares"
            ));
        }
        out.extend_from_slice(&chunk[..read]);
    }
    let rest = decoder.finish();
    if !rest.is_empty() {
        return Err(format!(
            "the container carries {} bytes after the compressed table",
            rest.len()
        ));
    }
    if out.len() as u64 != declared {
        return Err(format!(
            "the decoded table is {} bytes but the container declares {declared}",
            out.len()
        ));
    }
    if builtin_format::hash_bytes(&out) != expected {
        return Err("the decoded table does not match the digest the container states".into());
    }
    Ok(out)
}

/// Generates the container from the sharded tables under `data_root`.
///
/// Every shard is required and validated: the directory of a namespace holds
/// exactly `0.lut` to `f.lut`, each a version 8 table of that namespace whose
/// records are in ascending key order and whose keys all start with the
/// shard's digit. The encoded table is decoded again and compared, so a
/// container that would not read back fails here and not in the field.
pub(crate) fn generate(data_root: &Path) -> Result<Vec<u8>, String> {
    let mut parsed = Vec::with_capacity(Class::ALL.len());
    for class in Class::ALL {
        parsed.push((class, read_shards(data_root, class)?));
    }
    let sources: Vec<(Class, &Lut)> = parsed.iter().map(|(class, lut)| (*class, lut)).collect();
    let payload = builtin_format::encode(&sources);
    let container = pack(&payload)?;
    if unpack(&container)? != payload {
        return Err("the container does not decode to the table that was encoded".into());
    }
    Ok(container)
}

/// Reads and validates the sixteen shards of one namespace.
pub(crate) fn read_shards(data_root: &Path, class: Class) -> Result<Lut, String> {
    let dir = data_root.join(class.data_dir());
    let listing = std::fs::read_dir(&dir).map_err(|err| {
        format!(
            "cannot read the {} shard directory {}: {err}",
            class.namespace(),
            dir.display()
        )
    })?;
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in listing {
        let entry = entry.map_err(|err| format!("cannot read {}: {err}", dir.display()))?;
        let kind = entry
            .file_type()
            .map_err(|err| format!("cannot read {}: {err}", entry.path().display()))?;
        if !kind.is_file() {
            return Err(format!(
                "{} is not a file; the {} shards are the sixteen files 0.lut to f.lut",
                entry.path().display(),
                class.namespace()
            ));
        }
        files.insert(
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        );
    }
    let mut shards = Vec::with_capacity(SHARD_COUNT);
    for index in 0..SHARD_COUNT {
        let name = shard_file(index);
        let Some(path) = files.remove(&name) else {
            return Err(format!(
                "the {} shard {name} is missing from {}: expected 0.lut to f.lut",
                class.namespace(),
                dir.display()
            ));
        };
        shards.push((index, path));
    }
    if !files.is_empty() {
        let extra: Vec<String> = files.into_keys().collect();
        return Err(format!(
            "{} is not a {} shard: the directory holds only 0.lut to f.lut, found {}",
            dir.display(),
            class.namespace(),
            extra.join(", ")
        ));
    }
    let mut entries = Vec::new();
    let mut strings = Vec::new();
    let mut unresolved = Vec::new();
    let mut duplicates = 0usize;
    for (index, path) in shards {
        require_version_eight(&path)?;
        let lut = Lut::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        if lut.namespace() != class {
            return Err(format!(
                "{} declares the {} namespace; the {} shards are {}",
                path.display(),
                lut.namespace().namespace(),
                class.namespace(),
                class.namespace()
            ));
        }
        let check = |key: Key| -> Result<(), String> {
            if shard_of(key) != index {
                return Err(format!(
                    "{} holds {} whose leading digit is {:x}: it belongs in {}",
                    path.display(),
                    key.canonical(),
                    shard_of(key),
                    shard_file(shard_of(key))
                ));
            }
            Ok(())
        };
        verify_shard_text(&path, class, index)?;
        for record in lut.entries() {
            check(record.hash)?;
        }
        for record in lut.strings() {
            check(record.hash)?;
        }
        for record in lut.unresolved() {
            check(record.hash)?;
        }
        entries.extend(lut.entries().iter().cloned());
        strings.extend(lut.strings().iter().cloned());
        unresolved.extend(lut.unresolved().iter().cloned());
        duplicates += lut.duplicates();
    }
    Ok(Lut::from_parts(
        class, entries, strings, unresolved, true, duplicates,
    ))
}

/// Checks every record line of one shard: the key belongs to the shard's
/// digit and the keys ascend. A line whose key is not a full-width hash is
/// left to the table parser, which reports it with its line number.
fn verify_shard_text(path: &Path, class: Class, index: usize) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    let mut buffer = Vec::new();
    let mut previous: Option<u64> = None;
    let mut number = 0usize;
    loop {
        buffer.clear();
        let read = reader
            .read_until(b'\n', &mut buffer)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        number += 1;
        let text = std::str::from_utf8(&buffer)
            .map_err(|_| format!("{}: line {number} is not UTF-8", path.display()))?;
        let trimmed = text.trim_end_matches(['\r', '\n']).trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let field = trimmed.split('\t').next().unwrap_or_default();
        let Some(hex) = field.strip_prefix("0x") else {
            continue; // the table parser reports a malformed key with its line number
        };
        if hex.len() != class.width() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue; // the table parser reports a malformed key with its line number
        }
        let Ok(value) = u64::from_str_radix(hex, 16) else {
            continue;
        };
        let key = class.key(value);
        if shard_of(key) != index {
            return Err(format!(
                "{} holds {} whose leading digit is {:x}: it belongs in {}",
                path.display(),
                key.canonical(),
                shard_of(key),
                shard_file(shard_of(key))
            ));
        }
        if let Some(last) = previous
            && value < last
        {
            return Err(format!(
                "{} holds {} after a larger key: a shard is in ascending key order",
                path.display(),
                key.canonical()
            ));
        }
        previous = Some(value);
    }
    Ok(())
}

/// The version declaration a built-in shard must begin with.
fn require_version_eight(path: &Path) -> Result<(), String> {
    use super::lut::VERSION_ROLES;
    let file = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut lines = std::io::BufReader::new(file).lines();
    for _ in 0..8 {
        let Some(line) = lines.next() else {
            break;
        };
        let line = line.map_err(|err| format!("{}: {err}", path.display()))?;
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty()
            || (trimmed.starts_with('#') && !trimmed.starts_with("# leonida-forge-lut:"))
        {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# leonida-forge-lut:") {
            let declared: u32 = rest.trim().parse().map_err(|_| {
                format!(
                    "{}: the version declaration is not a number",
                    path.display()
                )
            })?;
            if declared != VERSION_ROLES {
                return Err(format!(
                    "{} declares LUT version {declared}; the built-in shards are version {VERSION_ROLES}",
                    path.display()
                ));
            }
            return Ok(());
        }
        break;
    }
    Err(format!(
        "{} does not begin with a LUT version declaration",
        path.display()
    ))
}

#[cfg(test)]
#[path = "builtin_artifact/tests.rs"]
mod tests;
