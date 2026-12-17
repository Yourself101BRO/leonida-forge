//! Opt-in differential check against real archives.
//!
//! The test reads a local GTA VI installation, so it is ignored by default and
//! cannot pass silently: an explicit run without the inputs panics with the
//! names it needs. Ordinary workspace tests therefore never depend on the game
//! installation and report this test as ignored, not as passed.
//!
//! Invocation:
//!
//! ```text
//! $env:LF_TEST_ARCHIVE = '<game>\common.rpf'
//! $env:LF_TEST_EXECUTABLE = '<game>\game_scarlett_master.exe'
//! $env:LF_TEST_LUT_ARTIFACT = '<build>\builtin.lutbin.zst'
//! cargo test -p lforge-core --test resolver_real_archive -- --ignored
//! ```

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use lforge_core::access::open_metadata;
use lforge_rage9::rpf::names::{
    Builtin, CandidateResult, CandidateSource, Key, MountPrefix, Resolver, StringTable, TableEntry,
    Types, Use,
};

/// The candidate fields the indexed contract promises. `Debug` of the outcome
/// stands in for `Hash`, which `CandidateOutcome` does not implement.
type Summary = (String, bool, String);

fn summary(candidate: &CandidateResult) -> Summary {
    (
        candidate.name.clone(),
        candidate.verified,
        format!("{:?}", candidate.outcome),
    )
}

fn promised(
    candidate: &CandidateResult,
    table: &StringTable,
    local_len: usize,
    hashes: &HashSet<u64>,
    keys: &HashSet<u32>,
) -> bool {
    if candidate.index < local_len {
        return true;
    }
    match table.entries()[candidate.index].declared {
        None => true,
        Some(Key::Hash64(hash)) => hashes.contains(&hash),
        Some(Key::Key32(key)) => keys.contains(&key),
        Some(Key::Metadata32(_)) => false,
    }
}

fn row_keys(entries: &[lforge_rage9::rpf::metadata::Entry]) -> (HashSet<u64>, HashSet<u32>) {
    let mut hashes = HashSet::new();
    let mut keys = HashSet::new();
    for entry in entries {
        if let Ok(Some(hash)) = &entry.name_hash {
            hashes.insert(*hash);
        }
        if let Ok(Some(key)) = &entry.name_key {
            keys.insert(*key);
        }
    }
    (hashes, keys)
}

fn counts<'a>(candidates: impl Iterator<Item = &'a CandidateResult>) -> HashMap<Summary, usize> {
    let mut counts = HashMap::new();
    for candidate in candidates {
        *counts.entry(summary(candidate)).or_insert(0) += 1;
    }
    counts
}

fn assert_same_sequence(left: &[Summary], right: &[Summary], what: &str) {
    assert_eq!(
        left.len(),
        right.len(),
        "{what}: {} versus {} candidates",
        left.len(),
        right.len()
    );
    if let Some((position, (left, right))) = left
        .iter()
        .zip(right)
        .enumerate()
        .find(|(_, (left, right))| left != right)
    {
        panic!("{what}: candidate {position} differs:\n left {left:?}\n right {right:?}");
    }
}

fn assert_same_counts(left: HashMap<Summary, usize>, right: HashMap<Summary, usize>, what: &str) {
    let keys: BTreeSet<&Summary> = left.keys().chain(right.keys()).collect();
    for key in keys {
        let left_count = left.get(key).copied().unwrap_or(0);
        let right_count = right.get(key).copied().unwrap_or(0);
        assert_eq!(
            left_count, right_count,
            "{what}: {key:?} appears {left_count} versus {right_count} times"
        );
    }
}

/// Reads a required file argument. A run without it fails instead of passing.
fn required(name: &str) -> PathBuf {
    let value = std::env::var_os(name).unwrap_or_else(|| {
        panic!(
            "{name} is not set; this test reads a local GTA VI installation and is ignored by \
             default. Run it explicitly with `-- --ignored` and set {name}."
        )
    });
    let path = PathBuf::from(value);
    assert!(
        path.is_file(),
        "{name} does not name a file: {}",
        path.display()
    );
    path
}

#[test]
#[ignore = "reads a local GTA VI installation; set LF_TEST_ARCHIVE and LF_TEST_EXECUTABLE"]
fn a_real_archive_matches_the_merged_resolver() {
    let archive = required("LF_TEST_ARCHIVE");
    let executable = required("LF_TEST_EXECUTABLE");
    let opened = open_metadata(&archive, 256 << 20, Some(&executable))
        .unwrap_or_else(|err| panic!("{}: {err}", archive.display()));
    let entries: Vec<_> = opened.metadata.entries().collect();
    assert!(!entries.is_empty(), "{} has no rows", archive.display());

    let types = Types::default();
    let prefix = MountPrefix::EMPTY;
    let artifact = required("LF_TEST_LUT_ARTIFACT");
    let builtin = Builtin::load_files(Some(&artifact), None);
    assert!(!builtin.is_empty());

    // Built-in only.
    let full = Resolver::new(builtin.table(), &types, prefix).resolve(&entries);
    let fast = Resolver::indexed(builtin.indexed(), &types, prefix).resolve(&entries);
    assert_eq!(fast.rows, full.rows, "built-in rows differ");
    assert_eq!(fast.unusable_rows, full.unusable_rows);
    let (hashes, keys) = row_keys(&entries);
    let full_promised: Vec<Summary> = full
        .candidates
        .iter()
        .filter(|candidate| promised(candidate, builtin.table(), 0, &hashes, &keys))
        .map(summary)
        .collect();
    assert_same_sequence(
        &fast.candidates.iter().map(summary).collect::<Vec<_>>(),
        &full_promised,
        "indexed built-in candidates",
    );

    // Local plus built-in, with local names taken from the rows the built-in
    // table actually resolved.
    let mut local = StringTable::default();
    let mut taken = 0;
    for row in &fast.rows {
        let Some(name) = row.resolution.names().first() else {
            continue;
        };
        if !name.verified {
            continue;
        }
        local.add(TableEntry {
            name: name.text.clone().into(),
            uses: Use::FILENAME,
            declared: None,
            context: None,
        });
        taken += 1;
        if taken >= 400 {
            break;
        }
    }
    for number in 0..2_000 {
        local.add(TableEntry {
            name: format!("not/in/the/archive/{number}.rpf").into(),
            uses: Use::FILENAME,
            declared: None,
            context: None,
        });
    }
    assert!(local.entries().len() > 400);

    let mut merged = local.clone();
    merged.merge(builtin.table().clone());
    let merged_full = Resolver::new(&merged, &types, prefix).resolve(&entries);
    let layered = Resolver::layered(&local, builtin.indexed(), &types, prefix).resolve(&entries);
    assert_eq!(layered.rows, merged_full.rows, "local rows differ");
    assert_eq!(layered.unusable_rows, merged_full.unusable_rows);

    let local_len = local.entries().len();
    let merged_local: Vec<Summary> = merged_full
        .candidates
        .iter()
        .filter(|candidate| candidate.index < local_len)
        .map(summary)
        .collect();
    let layered_local: Vec<Summary> = layered
        .candidates
        .iter()
        .filter(|candidate| candidate.source == CandidateSource::Local)
        .map(summary)
        .collect();
    assert_same_sequence(&layered_local, &merged_local, "local candidates");

    let merged_builtin: Vec<Summary> = merged_full
        .candidates
        .iter()
        .filter(|candidate| {
            candidate.index >= local_len && promised(candidate, &merged, local_len, &hashes, &keys)
        })
        .map(summary)
        .collect();
    let layered_builtin: Vec<Summary> = layered
        .candidates
        .iter()
        .filter(|candidate| candidate.source == CandidateSource::Builtin)
        .map(summary)
        .collect();
    assert_same_sequence(&layered_builtin, &merged_builtin, "built-in candidates");

    assert_same_counts(
        counts(layered.candidates.iter()),
        counts(
            merged_full
                .candidates
                .iter()
                .filter(|candidate| promised(candidate, &merged, local_len, &hashes, &keys)),
        ),
        "promised candidates",
    );
}
