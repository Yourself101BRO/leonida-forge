use super::*;

fn parse(text: &str) -> StringTable {
    StringTable::parse(text.as_bytes())
}

#[test]
fn parses_candidate_paths_and_mappings() {
    let table = parse(
        "\u{FEFF}# local names\r\n\
         packs/inner.rpf\r\n\
         \r\n\
         hash64:0x3FC602FCF22D7472\tSub/Dir/Item.Name\r\n\
         key32:B7076B62\treadme.txt\r\n",
    );
    assert_eq!(table.skipped(), 0);
    assert_eq!(table.duplicates(), 0);
    assert_eq!(table.candidates(), 1);
    assert_eq!(table.mappings(), 2);
    assert_eq!(
        table.entries(),
        [
            TableEntry {
                name: "packs/inner.rpf".into(),
                uses: Use::FILENAME,
                declared: None,
                context: None,
            },
            TableEntry {
                name: "Sub/Dir/Item.Name".into(),
                uses: Use::FILENAME,
                declared: Some(Key::Hash64(0x3FC6_02FC_F22D_7472)),
                context: None,
            },
            TableEntry {
                name: "readme.txt".into(),
                uses: Use::FILENAME,
                declared: Some(Key::Key32(0xB707_6B62)),
                context: None,
            },
        ]
    );
}

#[test]
fn keeps_plain_lines_as_candidate_paths() {
    // The original `.names.txt` format: one path per line, CRLF accepted.
    let table = parse("a.rpf\r\nB\\C.rpf\n");
    assert_eq!(table.candidates(), 2);
    assert_eq!(table.entries()[1].name, "B\\C.rpf");
    assert!(table.entries()[1].declared.is_none());
}

#[test]
fn skips_malformed_lines_without_guessing() {
    let table = parse(
        "good.rpf\n\
         hash64:nothex\tname\n\
         sha256:0011\tname\n\
         key32:100000000\tname\n\
         hash64:0x1\ttwo\ttabs\n\
         hash64:0x1\t\n\
         path\twith\ttab\n\
         bad\u{7f}byte\n",
    );
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].name, "good.rpf");
    assert_eq!(table.skipped(), 7);
}

#[test]
fn keeps_a_valid_line_longer_than_the_former_limit() {
    let long = format!("path/{}.rpf", "x".repeat(5000));
    let table = parse(&format!("{long}\n"));
    assert_eq!(table.skipped(), 0);
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].name, long);
}

#[test]
fn rejects_invalid_utf8_and_controls() {
    let mut bytes = b"ok.rpf\n".to_vec();
    bytes.extend_from_slice(b"bad\xffname\n");
    bytes.extend_from_slice(b"nul\0name\n");
    bytes.extend_from_slice(b"esc\x1bname\n");
    bytes.extend_from_slice("c1\u{9b}name\n".as_bytes());
    bytes.extend_from_slice("bidi\u{202e}name\n".as_bytes());
    let table = StringTable::parse(&bytes);
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.skipped(), 5);
}

#[test]
fn drops_exact_duplicates_and_keeps_distinct_spellings() {
    let table = parse(
        "a.rpf\n\
         a.rpf\n\
         A.rpf\n\
         hash64:0x1\tsame\n\
         hash64:0x1\tsame\n",
    );
    assert_eq!(table.entries().len(), 3);
    assert_eq!(table.duplicates(), 2);
    assert_eq!(table.candidates(), 2);
    assert_eq!(table.mappings(), 1);
}

#[test]
fn keeps_a_final_record_without_a_newline() {
    let table = StringTable::parse(b"one.rpf\ntwo");
    assert_eq!(table.entries().len(), 2);
    assert_eq!(table.entries()[1].name, "two");
}

#[test]
fn merges_luts_and_tables_without_duplicates() {
    let hash = crate::rpf::names::hash64(b"synthetic/asset");
    let lut = crate::rpf::names::Lut::new(
        crate::rpf::names::Class::Hash64,
        [(
            crate::rpf::names::Key::Hash64(hash),
            "synthetic/asset.bin".to_string(),
        )],
    )
    .unwrap();
    let mut table = parse("synthetic/asset.bin\n");
    // A candidate path and a declared mapping are separate entries even when
    // they name the same string; the resolver merges them by text per row.
    assert_eq!(table.merge_lut(&lut), 1);
    assert_eq!(table.duplicates(), 0);
    assert_eq!(table.candidates(), 1);
    assert_eq!(table.mappings(), 1);

    let second = parse("other/file.rpf\n");
    assert_eq!(table.merge(second), 1);
    assert_eq!(table.entries().len(), 3);
    assert_eq!(table.entries()[2].name, "other/file.rpf");
}

#[test]
fn reads_a_complete_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("names.txt");
    std::fs::write(&path, "one.rpf\r\ntwo.rpf\r\n").unwrap();
    let table = StringTable::read(&path).unwrap();
    assert_eq!(table.entries().len(), 2);
    assert_eq!(table.entries()[1].name, "two.rpf");
}

#[test]
fn accepts_a_zero_hash_mapping() {
    let table = parse("hash64:0x0\tempty name is not empty text\n");
    assert_eq!(
        table.entries()[0].declared,
        Some(Key::Hash64(0)),
        "an explicit zero is still a declared key"
    );
}

#[test]
fn indexes_declared_keys_and_leaves_paths_out() {
    let table = parse(
        "hash64:0x7\tfirst\n\
         path.rpf\n\
         hash64:0x9\tother\n\
         hash64:0x7\tsecond\n",
    );
    let indexed = IndexedTable::new(table);
    assert_eq!(indexed.paths(), [1], "a candidate path has no declared key");
    let matching = indexed.matching(Key::Hash64(7));
    assert_eq!(matching, [0, 3], "one key keeps its table order");
    assert!(indexed.matching(Key::Hash64(9)).len() == 1);
    assert!(indexed.matching(Key::Hash64(8)).is_empty());
    assert!(
        indexed.matching(Key::Key32(7)).is_empty(),
        "the same value in another class is a different key"
    );
}

/// An index is built with its table and the table is not reachable mutably
/// while the index exists. Different tables of the same length therefore
/// cannot be paired with the wrong index: two indexed tables answer with their
/// own entries.
#[test]
fn an_index_always_travels_with_its_table() {
    let first = IndexedTable::new(parse("hash64:0x7\tfirst\n"));
    let second = IndexedTable::new(parse("hash64:0x8\tsecond\n"));
    assert_eq!(
        first.table().entries().len(),
        second.table().entries().len()
    );
    assert_eq!(first.matching(Key::Hash64(7)), [0]);
    assert!(first.matching(Key::Hash64(8)).is_empty());
    assert_eq!(second.matching(Key::Hash64(8)), [0]);
    assert!(second.matching(Key::Hash64(7)).is_empty());
}

#[test]
fn a_mutated_table_is_indexed_again_explicitly() {
    let mut table = parse("hash64:0x7\tfirst\n");
    // The snapshot cannot see an entry added to the table afterwards.
    let snapshot = IndexedTable::new(table.clone());
    table.merge(parse("hash64:0x8\tsecond\n"));
    assert!(snapshot.matching(Key::Hash64(8)).is_empty());
    // Taking the table back makes the next index explicit.
    assert_eq!(snapshot.into_table().entries().len(), 1);
    table.merge(parse("hash64:0x9\tthird\n"));
    let rebuilt = IndexedTable::new(table);
    assert_eq!(rebuilt.matching(Key::Hash64(7)), [0]);
    assert_eq!(rebuilt.matching(Key::Hash64(8)), [1]);
    assert_eq!(rebuilt.matching(Key::Hash64(9)), [2]);
}

#[test]
fn a_lookup_asks_for_the_role_its_context_needs() {
    let key = Key::Hash64(0x0000_0000_0000_0007);
    let mut table = StringTable::default();
    for (name, uses) in [
        ("a/b", Use::FILENAME),
        ("a stored value", Use::TEXT),
        ("fMass", Use::IDENTIFIER),
        ("no role", Use::UNKNOWN),
    ] {
        table.add(TableEntry {
            name: name.into(),
            uses,
            declared: Some(key),
            context: None,
        });
    }
    let names = |requested| {
        table
            .matching_use(key, requested)
            .map(|entry| entry.name.as_ref())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(Use::FILENAME), ["a/b"]);
    assert_eq!(names(Use::TEXT), ["a stored value"]);
    assert_eq!(names(Use::IDENTIFIER), ["fMass"]);
    assert_eq!(names(Use::UNKNOWN), ["no role"]);
}
