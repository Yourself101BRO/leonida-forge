use std::collections::HashSet;
use std::sync::Arc;
use std::thread;

use super::*;
use crate::rpf::metadata::{Location, RecordLayout};
use crate::rpf::names::table::IndexedTable;
use crate::rpf::names::{
    Lut, MountPrefix, StringTable, TableEntry, Unresolved, Use, hash64, joaat,
};

fn entry(row: u32, type_id: Option<u8>, hash: Option<u64>, key: Option<u32>) -> Entry {
    Entry {
        row,
        location: Ok(type_id.map(|type_id| Location {
            layout: RecordLayout::F,
            payload_offset: 0,
            stored_len: 0,
            logical_len: 0,
            type_id,
            mode: 0,
        })),
        name_hash: Ok(hash),
        name_key: Ok(key),
        chunks: Ok(None),
        payload_transform: Ok(false),
        payload_cipher: Ok(None),
        payload_range: Ok(None),
        read_source: Ok(None),
        payload_end: None,
    }
}

fn parse(text: &str) -> StringTable {
    StringTable::parse(text.as_bytes())
}

fn resolve(table: &StringTable, entries: &[Entry]) -> ResolutionSet {
    Resolver::new(table, &Types::default(), MountPrefix::EMPTY).resolve(entries)
}

#[test]
fn reports_unresolved_rows_with_their_namespace() {
    let entries = [
        entry(0, Some(0), Some(0x1234), None),
        entry(1, Some(255), None, Some(0x5678)),
        entry(2, Some(11), Some(1), Some(2)),
        entry(3, Some(13), Some(3), Some(4)),
    ];
    let resolved = resolve(&StringTable::default(), &entries);
    assert_eq!(resolved.unusable_rows, 0);
    assert_eq!(resolved.rows.len(), 4);
    assert_eq!(resolved.rows[0].namespace, Namespace::Hash64);
    assert_eq!(resolved.rows[1].namespace, Namespace::Key32);
    // Type 11 uses the 32-bit class, established from the executable's
    // per-type tables.
    assert_eq!(resolved.rows[2].namespace, Namespace::Key32);
    // A type with no established class and both keys stays unknown.
    assert_eq!(resolved.rows[3].namespace, Namespace::Unknown);
    for row in &resolved.rows {
        assert_eq!(row.resolution, Resolution::Unresolved);
    }
}

#[test]
fn resolves_a_unique_candidate_path() {
    let entries = [entry(3, Some(0), Some(hash64(b"packs/inner")), None)];
    let table = parse("packs/inner.rpf\n");
    let resolved = resolve(&table, &entries);
    let row = resolved.row(3).unwrap();
    assert_eq!(
        row.resolution,
        Resolution::Resolved(vec![Name {
            text: "packs/inner.rpf".to_string(),
            declared: false,
            algorithm: Class::Hash64,
            verified: true,
            context: None,
        }])
    );
    assert_eq!(row.namespace, Namespace::Hash64);
    assert_eq!(
        resolved.candidates[0].outcome,
        CandidateOutcome::Matched(vec![3])
    );
}

#[test]
fn keeps_spellings_of_one_name_but_not_as_ambiguity() {
    let entries = [entry(0, Some(0), Some(hash64(b"packs/inner")), None)];
    let table = parse("packs/inner.rpf\nPACKS\\INNER.rpf\n");
    let resolved = resolve(&table, &entries);
    let row = &resolved.rows[0];
    let Resolution::Resolved(names) = &row.resolution else {
        panic!("expected one resolved name, got {:?}", row.resolution);
    };
    assert_eq!(names.len(), 2);
    assert_eq!(names[0].text, "packs/inner.rpf");
    assert_eq!(names[1].text, "PACKS\\INNER.rpf");
}

#[test]
fn reports_different_names_with_one_key_as_ambiguous() {
    let hash = hash64(b"alpha");
    let entries = [entry(0, Some(0), Some(hash), None)];
    let table = parse(&format!(
        "hash64:{hash:016X}\talpha\nhash64:{hash:016X}\tbeta\n"
    ));
    let resolved = resolve(&table, &entries);
    let Resolution::Ambiguous(names) = &resolved.rows[0].resolution else {
        panic!("expected ambiguity, got {:?}", resolved.rows[0].resolution);
    };
    assert_eq!(
        names
            .iter()
            .map(|name| (name.text.as_str(), name.verified))
            .collect::<Vec<_>>(),
        [("alpha", true), ("beta", false)]
    );
    assert_eq!(resolved.rows[0].namespace, Namespace::Hash64);
}

#[test]
fn verifies_a_mapping_only_when_the_name_reproduces_the_key() {
    let hash = hash64(b"props/crate");
    let entries = [entry(0, Some(0), Some(hash), None)];
    // The full path is normalized and reduced to its stem before hashing.
    let table = parse(&format!("hash64:{hash:016X}\tProps/Crate.ydr\n"));
    let resolved = resolve(&table, &entries);
    let Name {
        verified,
        declared,
        algorithm,
        ..
    } = &resolved.rows[0].resolution.names()[0];
    assert!(*verified);
    assert!(*declared);
    assert_eq!(*algorithm, Class::Hash64);

    // A name that does not hash to the declared key stays a suggestion.
    let table = parse(&format!("hash64:{hash:016X}\tnothing/like/it\n"));
    let resolved = resolve(&table, &entries);
    assert!(!resolved.rows[0].resolution.names()[0].verified);
    assert_eq!(
        resolved.rows[0].resolution.names()[0].text,
        "nothing/like/it"
    );
}

#[test]
fn never_mixes_the_32_and_64_bit_namespaces() {
    let key = joaat(b"readme");
    let entries = [entry(0, Some(255), None, Some(key))];
    let hash64_mapping = parse(&format!("hash64:{key:016X}\treadme\n"));
    let resolved = resolve(&hash64_mapping, &entries);
    assert_eq!(resolved.rows[0].resolution, Resolution::Unresolved);
    assert_eq!(
        resolved.candidates[0].outcome,
        CandidateOutcome::NoRow,
        "a 64-bit mapping must not address a 32-bit row"
    );

    let key32_mapping = parse(&format!("key32:{key:08X}\treadme\n"));
    let resolved = resolve(&key32_mapping, &entries);
    assert_eq!(resolved.rows[0].namespace, Namespace::Key32);
    assert!(resolved.rows[0].resolution.is_resolved());
}

#[test]
fn path_candidates_must_match_the_type_too() {
    let hash = hash64(b"shared");
    let entries = [
        entry(0, Some(0), Some(hash), None),
        entry(1, Some(5), Some(hash), None),
    ];
    let table = parse("shared.rpf\n");
    let resolved = resolve(&table, &entries);
    assert_eq!(resolved.rows[0].resolution.names().len(), 1);
    assert_eq!(resolved.rows[1].resolution, Resolution::Unresolved);
}

#[test]
fn reports_unusable_candidates_and_rows() {
    let entries = [entry(0, Some(0), Some(hash64(b"item")), None)];
    let table = parse("missing.rpf\nmodel.ydr\n");
    let resolved = resolve(&table, &entries);
    assert_eq!(resolved.rows[0].resolution, Resolution::Unresolved);
    assert_eq!(resolved.candidates[0].outcome, CandidateOutcome::NoRow);
    assert_eq!(
        resolved.candidates[1].outcome,
        CandidateOutcome::Unresolved(Unresolved::UnknownExtension(b"ydr".to_vec()))
    );

    let mut malformed = [entry(0, Some(0), Some(hash64(b"item")), None)];
    malformed[0].name_hash = Err("bad".to_string());
    let resolved = resolve(&StringTable::default(), &malformed);
    assert_eq!(resolved.unusable_rows, 1);
    assert_eq!(resolved.rows[0].resolution, Resolution::Unresolved);
}

#[test]
fn one_spelling_from_two_sources_is_kept_once() {
    let hash = hash64(b"item");
    let entries = [entry(0, Some(0), Some(hash), None)];
    let table = parse(&format!("item.rpf\nhash64:{hash:016X}\titem.rpf\n"));
    let resolved = resolve(&table, &entries);
    assert_eq!(
        resolved.rows[0].resolution,
        Resolution::Resolved(vec![Name {
            text: "item.rpf".to_string(),
            declared: false,
            algorithm: Class::Hash64,
            verified: true,
            context: None,
        }])
    );
}

#[test]
fn keeps_the_stored_keys_untouched() {
    let hash = hash64(b"item");
    let key = joaat(b"item");
    let entries = [entry(0, Some(0), Some(hash), Some(key))];
    let table = parse(&format!(
        "hash64:{hash:016X}\titem\nkey32:{key:08X}\titem\n"
    ));
    let resolved = resolve(&table, &entries);
    assert!(resolved.rows[0].resolution.is_resolved());
    assert_eq!(entries[0].name_hash, Ok(Some(hash)));
    assert_eq!(entries[0].name_key, Ok(Some(key)));
    assert_eq!(resolved.rows[0].namespace, Namespace::Hash64);
}

/// One key may carry a path and a stored value. A lookup that names archive
/// entries takes the path, and the stored value stays available for the context
/// that wants it instead of competing for the same row.
#[test]
fn a_stored_value_is_not_taken_for_a_file_name() {
    let hash = hash64(b"a/b");
    let entries = [entry(0, Some(0), Some(hash), None)];
    // One key, two records: only one of them can be a preimage of the key, and
    // both are stored because both were found for it.
    let text = format!(
        "# leonida-forge-lut: 6\n# namespace: hash64\n\n\
         {0}\tHe was a good man.\ttext\n{0}\ta/b\tfilename\n",
        Key::Hash64(hash).canonical()
    );
    let lut = Lut::parse(text.as_bytes()).unwrap();
    assert_eq!(lut.keys(), 1, "both texts belong to one key");
    let mut table = StringTable::default();
    table.merge_lut(&lut);
    assert_eq!(table.entries().len(), 2, "the table keeps both texts");
    let resolved = resolve(&table, &entries);
    assert_eq!(
        resolved.rows[0].resolution,
        Resolution::Resolved(vec![Name {
            text: "a/b".to_string(),
            declared: true,
            algorithm: Class::Hash64,
            verified: true,
            context: None,
        }])
    );
    assert_eq!(
        resolved.candidates.len(),
        1,
        "the stored value is not a candidate for a row's name"
    );
}

/// A table written before records carried a use still names rows, but never
/// displaces a name that is known to be a file name.
#[test]
fn an_unclassified_record_names_only_what_nothing_else_names() {
    let hash = hash64(b"a/b");
    let other = hash64(b"other");
    let entries = [
        entry(0, Some(0), Some(hash), None),
        entry(1, Some(0), Some(other), None),
    ];
    let mut table = StringTable::default();
    // One key, two records: the filename one wins even though the unclassified
    // one is listed first.
    table.add(TableEntry {
        name: "unclassified".into(),
        uses: Use::UNKNOWN,
        declared: Some(Key::Hash64(hash)),
        context: None,
    });
    table.add(TableEntry {
        name: "a/b".into(),
        uses: Use::FILENAME,
        declared: Some(Key::Hash64(hash)),
        context: None,
    });
    // The other key is named only by an unclassified record, which the fallback
    // pass still applies.
    table.add(TableEntry {
        name: "other".into(),
        uses: Use::UNKNOWN,
        declared: Some(Key::Hash64(other)),
        context: None,
    });
    let resolved = resolve(&table, &entries);
    assert_eq!(
        resolved.rows[0].resolution.names()[0].text,
        "a/b",
        "the unclassified record must not compete with a file name"
    );
    assert_eq!(
        resolved.rows[0].resolution.names().len(),
        1,
        "the row is named once, not made ambiguous"
    );
    assert_eq!(resolved.rows[1].resolution.names().len(), 1);
    assert_eq!(resolved.rows[1].resolution.names()[0].text, "other");
}

/// The fields the indexed diagnostic contract promises for a candidate. The
/// source and index are excluded: a built-in entry's position in a merged table
/// depends on which duplicate local entries were dropped, and the layered
/// resolver never builds that table.
fn reported(candidate: &CandidateResult) -> (String, bool, CandidateOutcome) {
    (
        candidate.name.clone(),
        candidate.verified,
        candidate.outcome.clone(),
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

fn row_keys(entries: &[Entry]) -> (HashSet<u64>, HashSet<u32>) {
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

/// Resolves `local` and `builtin` separately and through one merged table of
/// both, then requires the same rows, ordering, ambiguity,
/// counts and promised candidates.
fn assert_layered_matches_merged(local: &StringTable, builtin: &StringTable, entries: &[Entry]) {
    let types = Types::default();
    let mut merged = local.clone();
    merged.merge(builtin.clone());
    let full = Resolver::new(&merged, &types, MountPrefix::EMPTY).resolve(entries);
    let indexed = IndexedTable::new(builtin.clone());
    let layered = Resolver::layered(local, &indexed, &types, MountPrefix::EMPTY).resolve(entries);

    assert_eq!(layered.rows, full.rows, "rows differ from the merged table");
    assert_eq!(
        layered.unusable_rows, full.unusable_rows,
        "unusable-row counts differ"
    );

    let local_len = local.entries().len();
    let (hashes, keys) = row_keys(entries);
    let full_local: Vec<&CandidateResult> = full
        .candidates
        .iter()
        .filter(|candidate| candidate.index < local_len)
        .collect();
    let layered_local: Vec<&CandidateResult> = layered
        .candidates
        .iter()
        .filter(|candidate| candidate.source == CandidateSource::Local)
        .collect();
    assert_eq!(
        layered_local.len(),
        full_local.len(),
        "the local report differs in size"
    );
    for (layered, full) in layered_local.iter().zip(&full_local) {
        assert_eq!(layered.index, full.index, "local entry order differs");
        assert_eq!(reported(layered), reported(full), "local candidate differs");
    }

    for candidate in &layered.candidates {
        assert!(
            full.candidates
                .iter()
                .any(|known| reported(known) == reported(candidate)),
            "the merged report lost a layered candidate: {candidate:?}"
        );
    }
    assert_eq!(
        layered.candidates.len(),
        full.candidates
            .iter()
            .filter(|candidate| promised(candidate, &merged, local_len, &hashes, &keys))
            .count(),
        "the layered report must hold exactly the promised candidates"
    );
    for candidate in &full.candidates {
        if promised(candidate, &merged, local_len, &hashes, &keys) {
            assert!(
                layered
                    .candidates
                    .iter()
                    .any(|known| reported(known) == reported(candidate)),
                "the layered report lost a promised candidate: {candidate:?}"
            );
        } else {
            assert!(
                candidate.index >= local_len,
                "an omitted candidate must be a built-in entry: {candidate:?}"
            );
            assert_eq!(
                candidate.outcome,
                CandidateOutcome::NoRow,
                "only an unrelated built-in entry may be omitted: {candidate:?}"
            );
        }
    }
}

/// The built-in-only path keeps every row and every promised candidate and
/// omits unrelated built-in entries that a full scan reports as `NoRow`.
fn assert_indexed_matches_full(builtin: &StringTable, entries: &[Entry]) {
    let types = Types::default();
    let full = Resolver::new(builtin, &types, MountPrefix::EMPTY).resolve(entries);
    let indexed = IndexedTable::new(builtin.clone());
    let fast = Resolver::indexed(&indexed, &types, MountPrefix::EMPTY).resolve(entries);
    let (hashes, keys) = row_keys(entries);

    assert_eq!(fast.rows, full.rows);
    assert_eq!(fast.unusable_rows, full.unusable_rows);
    assert_eq!(
        fast.candidates.len(),
        full.candidates
            .iter()
            .filter(|candidate| promised(candidate, builtin, 0, &hashes, &keys))
            .count(),
        "the indexed report must hold exactly the promised candidates"
    );
    assert!(fast.candidates.len() <= full.candidates.len());
    for candidate in &fast.candidates {
        assert_eq!(candidate.source, CandidateSource::Builtin);
        let expected = full
            .candidates
            .iter()
            .find(|known| known.index == candidate.index)
            .expect("an indexed candidate comes from the table");
        assert_eq!(reported(candidate), reported(expected));
    }
    for candidate in &full.candidates {
        if promised(candidate, builtin, 0, &hashes, &keys) {
            assert!(
                fast.candidates
                    .iter()
                    .any(|known| reported(known) == reported(candidate)),
                "the indexed report lost a candidate that addresses a row: {candidate:?}"
            );
        } else {
            assert_eq!(
                candidate.outcome,
                CandidateOutcome::NoRow,
                "only an unrelated entry may be omitted: {candidate:?}"
            );
        }
    }
}

#[test]
fn an_indexed_builtin_resolution_matches_a_full_scan() {
    let hash = hash64(b"a/b");
    let unrelated = hash64(b"unrelated");
    let table = parse(&format!(
        "missing.rpf\nhash64:{hash:016X}\ta/b\nhash64:{unrelated:016X}\telsewhere"
    ));
    let entries = [entry(0, Some(0), Some(hash), None)];
    assert_indexed_matches_full(&table, &entries);
    let full = resolve(&table, &entries);
    assert_eq!(full.candidates.len(), 3);
}

#[test]
fn a_layered_resolution_matches_the_merged_table_on_every_contract() {
    let hash = hash64(b"a/b");
    let key = joaat(b"readme");
    let unrelated = hash64(b"unrelated");
    let collision = 0x1234_5678u64;
    let local = parse(&format!(
        "a/b.rpf\n\
         missing.rpf\n\
         hash64:{hash:016X}\ta/b\n\
         hash64:{hash:016X}\tA/B\n\
         hash64:{hash:016X}\tshared\n\
         key32:{key:08X}\treadme\n\
         hash64:{key:016X}\tlocal-64\n\
         hash64:{collision:016X}\tcollision\n\
         key32:{collision:08X}\tcollision\n"
    ));
    let builtin = parse(&format!(
        "builtin/only.rpf\n\
         hash64:{hash:016X}\ta/b\n\
         hash64:{hash:016X}\tbuiltin-alias\n\
         key32:{key:08X}\treadme-builtin\n\
         hash64:{key:016X}\tbuiltin-64\n\
         hash64:{unrelated:016X}\tunrelated\n"
    ));
    let mut entries = vec![
        entry(0, Some(0), Some(hash), None),
        entry(1, Some(255), None, Some(key)),
        entry(2, Some(0), Some(unrelated), None),
        entry(3, Some(255), None, Some(collision as u32)),
        entry(4, Some(11), None, Some(key)),
    ];
    let mut broken = entry(5, Some(0), Some(hash), None);
    broken.name_hash = Err("the row's name hash did not parse".to_string());
    entries.push(broken);

    assert_layered_matches_merged(&local, &builtin, &entries);

    // The cases the contract names are present, not only equal.
    let types = Types::default();
    let indexed = IndexedTable::new(builtin.clone());
    let layered = Resolver::layered(&local, &indexed, &types, MountPrefix::EMPTY).resolve(&entries);
    assert!(
        layered.rows[0].resolution.is_ambiguous(),
        "same key, three names"
    );
    assert!(
        layered.rows[1].resolution.is_ambiguous(),
        "32-bit collision"
    );
    assert!(
        layered.rows[3].resolution.is_resolved(),
        "collision resolves by class"
    );
    assert!(
        layered.rows[4].resolution.is_ambiguous(),
        "two 32-bit names claim the row"
    );
    assert!(layered.rows[5].resolution.is_unresolved());
    // A 64-bit mapping cannot address the 32-bit class row, and keeps its
    // NoRow outcome because the local table owns it.
    assert!(
        layered
            .candidates
            .iter()
            .any(|candidate| candidate.name == "local-64"
                && candidate.source == CandidateSource::Local
                && candidate.outcome == CandidateOutcome::NoRow),
        "a 64-bit local mapping must not address a 32-bit row"
    );
    assert_eq!(layered.unusable_rows, 1);
    assert!(
        layered
            .candidates
            .iter()
            .any(|candidate| candidate.source == CandidateSource::Local && !candidate.verified),
        "an unconfirmed local mapping stays reported"
    );
    assert!(
        layered.candidates.iter().any(|candidate| matches!(
            candidate.outcome,
            CandidateOutcome::NoRow
        ) && candidate.source == CandidateSource::Local),
        "an unmatched local entry keeps its NoRow outcome"
    );
}

#[test]
fn a_local_only_layered_resolution_equals_the_exhaustive_resolver() {
    let hash = hash64(b"a/b");
    let local = parse(&format!(
        "a/b.rpf\nmissing.rpf\nhash64:{hash:016X}\ta/b-other"
    ));
    let entries = [entry(0, Some(0), Some(hash), None)];
    let full = resolve(&local, &entries);
    let layered = Resolver::layered(
        &local,
        &IndexedTable::default(),
        &Types::default(),
        MountPrefix::EMPTY,
    )
    .resolve(&entries);
    assert_eq!(layered, full);
}

/// A local entry that repeats a built-in name and key is the entry the merge
/// would have kept, with both uses. The built-in copy is not a second
/// candidate.
#[test]
fn a_built_in_duplicate_only_contributes_its_uses() {
    let hash = hash64(b"a/b");
    let mut local = StringTable::default();
    local.add(TableEntry {
        name: "unclassified".into(),
        uses: Use::UNKNOWN,
        declared: Some(Key::Hash64(hash)),
        context: None,
    });
    let mut builtin = StringTable::default();
    builtin.add(TableEntry {
        name: "unclassified".into(),
        uses: Use::FILENAME,
        declared: Some(Key::Hash64(hash)),
        context: None,
    });
    builtin.add(TableEntry {
        name: "winner".into(),
        uses: Use::FILENAME,
        declared: Some(Key::Hash64(hash)),
        context: None,
    });
    let entries = [entry(0, Some(0), Some(hash), None)];

    assert_layered_matches_merged(&local, &builtin, &entries);

    let indexed = IndexedTable::new(builtin);
    let layered = Resolver::layered(&local, &indexed, &Types::default(), MountPrefix::EMPTY)
        .resolve(&entries);
    // The merged local entry carries FILENAME from the built-in copy, so both
    // names claim the row in the first pass and the result is ambiguous.
    assert!(layered.rows[0].resolution.is_ambiguous());
    assert_eq!(
        layered
            .candidates
            .iter()
            .filter(|candidate| candidate.source == CandidateSource::Local)
            .count(),
        1,
        "the built-in copy is not a second candidate"
    );
}

#[test]
fn empty_tables_and_empty_rows_resolve_to_nothing() {
    let types = Types::default();
    let empty = IndexedTable::default();
    let layered =
        Resolver::layered(&StringTable::default(), &empty, &types, MountPrefix::EMPTY).resolve(&[]);
    assert_eq!(layered, ResolutionSet::default()); // rows/candidates empty, 0 unusable
    let builtin_only = Resolver::indexed(&empty, &types, MountPrefix::EMPTY).resolve(&[]);
    assert_eq!(builtin_only, ResolutionSet::default());
    let exhaustive =
        Resolver::new(&StringTable::default(), &types, MountPrefix::EMPTY).resolve(&[]);
    assert_eq!(exhaustive, ResolutionSet::default());
}

/// Work is bounded by the local table and the rows, not by the number of names
/// the application carries. A built-in table with many unrelated entries must
/// not add candidates or scans.
#[test]
fn layered_work_does_not_scale_with_the_builtin_table() {
    let hash = hash64(b"present");
    let mut builtin = StringTable::default();
    for number in 0..50_000u64 {
        builtin.add(TableEntry {
            name: format!("unrelated/{number}.rpf").into(),
            uses: Use::FILENAME,
            declared: Some(Key::Hash64(number.wrapping_mul(2))),
            context: None,
        });
    }
    builtin.add(TableEntry {
        name: "present".into(),
        uses: Use::FILENAME,
        declared: Some(Key::Hash64(hash)),
        context: None,
    });
    builtin.add(TableEntry {
        name: "present.too".into(),
        uses: Use::FILENAME,
        declared: Some(Key::Hash64(hash)),
        context: None,
    });
    let local = parse("local.rpf\nmissing.rpf\n");
    let entries = [entry(0, Some(0), Some(hash), None)];

    let indexed = IndexedTable::new(builtin.clone());
    let layered = Resolver::layered(&local, &indexed, &Types::default(), MountPrefix::EMPTY)
        .resolve(&entries);
    let exhaustive = resolve(&builtin, &entries);
    assert!(
        layered.candidates.len() <= local.entries().len() + 2,
        "the layered report has {} candidates",
        layered.candidates.len()
    );
    assert!(
        exhaustive.candidates.len() >= 50_000,
        "the fixture must be large enough to show the difference"
    );
    assert_layered_matches_merged(&local, &builtin, &entries);
}

#[test]
fn equal_length_builtin_tables_keep_their_own_answers() {
    let first_hash = hash64(b"first");
    let second_hash = hash64(b"second");
    let first = IndexedTable::new(parse(&format!("hash64:{first_hash:016X}\tfirst")));
    let second = IndexedTable::new(parse(&format!("hash64:{second_hash:016X}\tsecond")));
    assert_eq!(
        first.table().entries().len(),
        second.table().entries().len()
    );
    let types = Types::default();
    let first_rows = [entry(0, Some(0), Some(first_hash), None)];
    let second_rows = [entry(0, Some(0), Some(second_hash), None)];
    let resolved = Resolver::indexed(&first, &types, MountPrefix::EMPTY).resolve(&first_rows);
    assert_eq!(resolved.rows[0].resolution.names()[0].text, "first");
    let resolved = Resolver::indexed(&second, &types, MountPrefix::EMPTY).resolve(&second_rows);
    assert_eq!(resolved.rows[0].resolution.names()[0].text, "second");
}

#[test]
fn repeated_and_concurrent_resolution_is_deterministic() {
    let hash = hash64(b"a/b");
    let key = joaat(b"readme");
    let local =
        StringTable::parse(format!("a/b.rpf\nkey32:{key:08X}\treadme\nmissing.rpf\n").as_bytes());
    let builtin = parse(&format!(
        "hash64:{hash:016X}\ta/b\nkey32:{key:08X}\treadme-builtin"
    ));
    let indexed = Arc::new(IndexedTable::new(builtin));
    let local = Arc::new(local);
    let entries: Arc<Vec<Entry>> = Arc::new(vec![
        entry(0, Some(0), Some(hash), None),
        entry(1, Some(255), None, Some(key)),
    ]);
    let types = Types::default();
    let expected =
        Resolver::layered(&local, &indexed, &types, MountPrefix::EMPTY).resolve(&entries);

    thread::scope(|scope| {
        for _ in 0..8 {
            let (local, indexed, entries, expected, types) =
                (&local, &indexed, &entries, &expected, &types);
            scope.spawn(move || {
                for _ in 0..20 {
                    let got = Resolver::layered(local, indexed, types, MountPrefix::EMPTY)
                        .resolve(entries);
                    assert_eq!(&got, expected);
                }
            });
        }
    });
}
