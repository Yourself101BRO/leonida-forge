//! Writes and checks the sharded built-in name table sources and the shared
//! artifact the distribution ships beside its executables.
//!
//! ```text
//! lforge-lutbin shard --input <lut> --output <dir>   split one canonical v8 table into 0.lut..f.lut
//! lforge-lutbin stage --output <dir>                 write builtin.lutbin.zst into <dir>
//! lforge-lutbin check <artifact>                     verify an artifact against the checked-out shards
//! ```
//!
//! `stage` and `check` read the shards under this crate's `data/` directory
//! unless `--data <dir>` names another root. Nothing here is part of the
//! application: the binary is a development and packaging tool and is not
//! shipped.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use lforge_rage9::rpf::names::builtin;
use lforge_rage9::rpf::names::lut::{Lut, VERSION_ROLES};
use lforge_rage9::rpf::names::{Class, Key};
use sha2::{Digest, Sha256};

const SHARDS: usize = 16;
const ARTIFACT: &str = "builtin.lutbin.zst";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("shard") => shard_command(&args[1..]),
        Some("stage") => stage_command(&args[1..]),
        Some("check") => check_command(&args[1..]),
        _ => Err(
            "usage: lforge-lutbin shard --input <lut> --output <dir> | stage --output <dir> \
             [--data <dir>] | check <artifact> [--data <dir>]"
                .to_string(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// The parsed command line: `--name value` pairs and positional arguments.
struct Options {
    named: Vec<(String, String)>,
    positional: Vec<String>,
}

impl Options {
    fn parse(args: &[String], valued: &[&str]) -> Result<Self, String> {
        let mut named = Vec::new();
        let mut positional = Vec::new();
        let mut index = 0;
        while index < args.len() {
            let arg = &args[index];
            if let Some(name) = arg.strip_prefix("--") {
                if !valued.contains(&name) {
                    return Err(format!("unknown option --{name}"));
                }
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("--{name} needs a value"))?;
                named.push((name.to_string(), value.clone()));
                index += 2;
            } else {
                positional.push(arg.clone());
                index += 1;
            }
        }
        Ok(Self { named, positional })
    }

    fn value(&self, name: &str) -> Option<String> {
        self.named
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }

    fn data_root(&self) -> PathBuf {
        match self.value("data") {
            Some(value) => PathBuf::from(value),
            None => Path::new(env!("CARGO_MANIFEST_DIR")).join("data"),
        }
    }
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Writes `bytes` to `path` through a temporary file in the same directory.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(format!(".partial-{}", std::process::id()));
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, bytes)
        .map_err(|err| format!("cannot write {}: {err}", temporary.display()))?;
    std::fs::rename(&temporary, path).map_err(|err| {
        let _ = std::fs::remove_file(&temporary);
        format!("cannot move the table into {}: {err}", path.display())
    })
}

fn stage_command(args: &[String]) -> Result<(), String> {
    let options = Options::parse(args, &["output", "data"])?;
    if !options.positional.is_empty() {
        return Err("stage takes no positional arguments".into());
    }
    let output = options
        .value("output")
        .ok_or("stage needs --output <dir>")?;
    let data = options.data_root();
    let bytes = builtin::generate_artifact(&data)?;
    let target = Path::new(&output).join(ARTIFACT);
    write_atomic(&target, &bytes)?;
    let payload = builtin::unpack_artifact(&bytes)?;
    println!(
        "staged {} bytes={} sha256={} payload={} payload_sha256={}",
        target.display(),
        bytes.len(),
        sha256(&bytes),
        payload.len(),
        sha256(&payload)
    );
    Ok(())
}

fn check_command(args: &[String]) -> Result<(), String> {
    let options = Options::parse(args, &["data"])?;
    let path = options
        .positional
        .first()
        .ok_or("check needs the artifact path")?;
    if options.positional.len() > 1 {
        return Err("check takes one artifact path".into());
    }
    let path = Path::new(path);
    let data = options.data_root();
    let bytes = std::fs::read(path)
        .map_err(|err| format!("the artifact {} is not present: {err}", path.display()))?;
    let payload = builtin::unpack_artifact(&bytes)
        .map_err(|reason| format!("the artifact {} is not valid: {reason}", path.display()))?;
    let expected = builtin::generate_artifact(&data)?;
    if bytes != expected {
        return Err(format!(
            "the artifact {} is stale: it does not match the tables under {}",
            path.display(),
            data.display()
        ));
    }
    println!(
        "ok {} bytes={} sha256={} payload={} payload_sha256={}",
        path.display(),
        bytes.len(),
        sha256(&bytes),
        payload.len(),
        sha256(&payload)
    );
    Ok(())
}

/// One line of the canonical table, with the key it names.
struct Line {
    key: Key,
    /// The bytes of the line without its terminator.
    body: Vec<u8>,
}

/// Splits one canonical v8 table into the sixteen hash-prefix shards.
fn shard_command(args: &[String]) -> Result<(), String> {
    let options = Options::parse(args, &["input", "output"])?;
    if !options.positional.is_empty() {
        return Err("shard takes no positional arguments".into());
    }
    let input = PathBuf::from(options.value("input").ok_or("shard needs --input <lut>")?);
    let output = PathBuf::from(
        options
            .value("output")
            .ok_or("shard needs --output <dir>")?,
    );
    let (class, header, lines) = read_table(&input)?;

    let mut buffers: Vec<Vec<u8>> = vec![header.clone(); SHARDS];
    let mut counts = [0usize; SHARDS];
    for line in &lines {
        let index = shard_of(class, line.key);
        buffers[index].extend_from_slice(&line.body);
        buffers[index].push(b'\n');
        counts[index] += 1;
    }
    for (index, buffer) in buffers.iter().enumerate() {
        let path = output.join(format!("{index:x}.lut"));
        write_atomic(&path, buffer)?;
    }
    // Every shard must read back as a version 8 table of the namespace with
    // the records the split put there.
    let mut total = 0usize;
    for (index, &expected) in counts.iter().enumerate() {
        let path = output.join(format!("{index:x}.lut"));
        let lut = Lut::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        if lut.namespace() != class {
            return Err(format!(
                "{} declares another namespace after the split",
                path.display()
            ));
        }
        let records = lut.entries().len() + lut.strings().len() + lut.unresolved().len();
        if records != expected {
            return Err(format!(
                "{} holds {records} records after the split of {expected} lines",
                path.display()
            ));
        }
        total += records;
    }
    let largest = (0..SHARDS)
        .max_by_key(|index| buffers[*index].len())
        .unwrap_or(0);
    println!(
        "sharded {} records into {}: {} shards, {total} records, largest {:x}.lut {} bytes, \
         total {} bytes",
        lines.len(),
        input.display(),
        SHARDS,
        largest,
        buffers[largest].len(),
        buffers.iter().map(Vec::len).sum::<usize>()
    );
    Ok(())
}

fn shard_of(class: Class, key: Key) -> usize {
    let shift = (class.width() - 1) * 4;
    ((key.value() >> shift) & 0xF) as usize
}

/// Reads a canonical version 8 table into its header lines and records.
fn read_table(path: &Path) -> Result<(Class, Vec<u8>, Vec<Line>), String> {
    let file = File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut header: Vec<u8> = Vec::new();
    let mut lines: Vec<Line> = Vec::new();
    let mut class: Option<Class> = None;
    let mut version: Option<u32> = None;
    let mut buffer = Vec::new();
    let mut number = 0usize;
    let mut previous: Option<u64> = None;
    loop {
        buffer.clear();
        let read = reader
            .read_until(b'\n', &mut buffer)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        number += 1;
        while buffer.last() == Some(&b'\n') || buffer.last() == Some(&b'\r') {
            buffer.pop();
        }
        let text = std::str::from_utf8(&buffer)
            .map_err(|_| format!("{}: line {number} is not UTF-8", path.display()))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            // Every shard keeps the header as it is in the table, including
            // the blank line between the header and the records.
            if lines.is_empty() {
                header.extend_from_slice(&buffer);
                header.push(b'\n');
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# leonida-forge-lut:") {
            let declared: u32 = rest.trim().parse().map_err(|_| {
                format!(
                    "{}: line {number}: the version is not a number",
                    path.display()
                )
            })?;
            if declared != VERSION_ROLES {
                return Err(format!(
                    "{}: line {number}: the table is version {declared}; only version {VERSION_ROLES} is sharded",
                    path.display()
                ));
            }
            version = Some(declared);
            header.extend_from_slice(&buffer);
            header.push(b'\n');
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# namespace:") {
            class = Some(Class::parse_namespace(rest.trim()).ok_or_else(|| {
                format!(
                    "{}: line {number}: unknown namespace {:?}",
                    path.display(),
                    rest.trim()
                )
            })?);
            header.extend_from_slice(&buffer);
            header.push(b'\n');
            continue;
        }
        if trimmed.starts_with('#') {
            if lines.is_empty() {
                header.extend_from_slice(&buffer);
                header.push(b'\n');
            }
            continue;
        }
        let Some(class) = class else {
            return Err(format!(
                "{}: line {number}: a record appears before the namespace",
                path.display()
            ));
        };
        if version.is_none() {
            return Err(format!(
                "{}: line {number}: a record appears before the version",
                path.display()
            ));
        }
        let field = trimmed.split('\t').next().unwrap_or_default();
        let hex = field.strip_prefix("0x").ok_or_else(|| {
            format!(
                "{}: line {number}: the record does not start with a hash",
                path.display()
            )
        })?;
        if hex.len() != class.width() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!(
                "{}: line {number}: {:?} is not a {} key",
                path.display(),
                field,
                class.namespace()
            ));
        }
        let value = u64::from_str_radix(hex, 16).map_err(|_| {
            format!(
                "{}: line {number}: the hash is not hexadecimal",
                path.display()
            )
        })?;
        if let Some(last) = previous
            && value < last
        {
            return Err(format!(
                "{}: line {number}: the key {field} is out of order; a canonical table is in ascending key order",
                path.display()
            ));
        }
        previous = Some(value);
        lines.push(Line {
            key: class.key(value),
            body: buffer.clone(),
        });
    }
    let Some(class) = class else {
        return Err(format!("{}: no namespace is declared", path.display()));
    };
    if version.is_none() {
        return Err(format!("{}: no version is declared", path.display()));
    }
    Ok((class, header, lines))
}
