use super::*;
use crate::rpf::names::{hash64, joaat};

fn lut(text: &str) -> Lut {
    Lut::parse(text.as_bytes()).unwrap()
}

#[test]
fn parses_the_canonical_format() {
    let hash = hash64(b"synthetic/asset");
    let text = format!(
        "\u{FEFF}# leonida-forge-lut: 1\r\n# namespace: hash64\r\n\r\n0x{hash:016X}\tsynthetic/asset.bin\r\n"
    );
    let parsed = lut(&text);
    assert_eq!(parsed.namespace(), Class::Hash64);
    assert_eq!(parsed.entries().len(), 1);
    assert_eq!(parsed.entries()[0].name, "synthetic/asset.bin");
    assert!(parsed.entries()[0].verified);
    assert_eq!(
        parsed.to_text(),
        text.trim_start_matches('\u{FEFF}').replace("\r\n", "\n")
    );
}

#[test]
fn keeps_different_names_for_one_hash_and_drops_exact_duplicates() {
    let hash = hash64(b"synthetic/asset");
    let text = format!(
        "# leonida-forge-lut: 1\n# namespace: hash64\n\
         0x{hash:016X}\tsynthetic/asset.bin\n\
         0x{hash:016X}\tsynthetic/other.bin\n\
         0x{hash:016X}\tsynthetic/asset.bin\n"
    );
    let parsed = lut(&text);
    assert_eq!(parsed.entries().len(), 2);
    assert_eq!(parsed.duplicates(), 1);
    assert!(parsed.entries()[0].verified);
    assert!(!parsed.entries()[1].verified);
}

#[test]
fn sorts_records_and_writes_uppercase_hashes() {
    let a = hash64(b"a");
    let z = hash64(b"z");
    let text = format!(
        "# leonida-forge-lut: 1\n# namespace: hash64\n\
         0x{z:016x}\tz.file\n\
         0x{a:016X}\ta.file\n"
    );
    let parsed = lut(&text);
    let output = parsed.to_text();
    let first = a.min(z);
    assert!(
        output.contains(&format!("0x{first:016X}")),
        "canonical hashes are uppercase: {output}"
    );
    let first_name = if first == a { "a.file" } else { "z.file" };
    let second_name = if first == a { "z.file" } else { "a.file" };
    assert!(
        output.find(first_name).unwrap() < output.find(second_name).unwrap(),
        "{output}"
    );
}

#[test]
fn preserves_spaces_inside_names() {
    let hash = hash64(b"synthetic/with space");
    let parsed = lut(&format!(
        "# leonida-forge-lut: 1\n# namespace: hash64\n0x{hash:016X}\tsynthetic/with space.bin\n"
    ));
    assert_eq!(parsed.entries()[0].name, "synthetic/with space.bin");
}

#[test]
fn rejects_malformed_declarations_and_records() {
    for text in [
        "# namespace: hash64\n0x0000000000000001\tname.bin\n",
        "# leonida-forge-lut: 4\n# namespace: hash64\n0x0000000000000001\tname.bin\n",
        "# leonida-forge-lut: 4\n# namespace: hash64\n0x0000000000000001\tname.bin\tname\n",
        "# leonida-forge-lut: 4\n# namespace: hash64\n0x0000000000000001\tname.bin\tname\tbogus\n",
        "# leonida-forge-lut: 4\n# namespace: hash64\n0x0000000000000001\tname.bin\tkind\tstored\n",
        "# leonida-forge-lut: 4\n# namespace: hash64\n0x0000000000000001\tname.bin\tunnamed\tstored\n",
        "# leonida-forge-lut: 1\n# namespace: other\n",
        "# leonida-forge-lut: 1\n0x0000000000000001\tname.bin\n",
        "# leonida-forge-lut: 1\n# namespace: hash64\n0x1\tname.bin\n",
        "# leonida-forge-lut: 1\n# namespace: hash64\n1234\tname.bin\n",
        "# leonida-forge-lut: 1\n# namespace: hash64\n0xZZZZZZZZZZZZZZZZ\tname.bin\n",
        "# leonida-forge-lut: 1\n# namespace: hash64\n0x0000000000000001\n",
        "# leonida-forge-lut: 2\n# namespace: hash64\n0x1\n",
        "# leonida-forge-lut: 2\n# namespace: hash64\n0x0000000000000001\ttext\tstring\n",
        "# leonida-forge-lut: 3\n# namespace: hash64\n0x0000000000000001\ttext\tfilename\n",
        "# leonida-forge-lut: 3\n# namespace: hash64\n0x0000000000000001\ttext\tstring\textra\n",
        "# leonida-forge-lut: 1\n# namespace: hash64\n0x0000000000000001\tsynthetic/\u{202e}bad.bin\n",
    ] {
        assert!(Lut::parse(text.as_bytes()).is_err(), "{text:?}");
    }
}

#[test]
fn string_records_round_trip_in_version_three() {
    let key = Key::Hash64(hash64(b"DiffuseTex"));
    let table = Lut::with_matches(
        Class::Hash64,
        [(
            Key::Hash64(hash64(b"synthetic/asset")),
            "synthetic/asset.bin".to_string(),
        )],
        [(key, "DiffuseTex".to_string())],
        [Key::Hash64(0x0000_0000_0000_0001)],
    )
    .unwrap();
    assert_eq!(table.strings().len(), 1);
    assert!(table.strings()[0].verified);
    assert_eq!(table.keys(), 3);
    let text = table.to_text();
    assert!(text.starts_with("# leonida-forge-lut: 3\n"), "{text}");
    assert!(text.contains("DiffuseTex\tstring\n"), "{text}");
    let parsed = lut(&text);
    assert_eq!(parsed.strings(), table.strings());
    assert_eq!(parsed.entries(), table.entries());
    assert_eq!(parsed.to_text(), text);
}

#[test]
fn a_filename_text_is_not_repeated_as_a_string() {
    let hash = hash64(b"synthetic/asset");
    let table = Lut::with_matches(
        Class::Hash64,
        [(Key::Hash64(hash), "synthetic/asset.bin".to_string())],
        [(Key::Hash64(hash), "synthetic/asset.bin".to_string())],
        [],
    )
    .unwrap();
    assert!(table.strings().is_empty());
    assert_eq!(table.duplicates(), 1);
    assert_eq!(table.keys(), 1);
    assert_eq!(table.named_keys(), 1);
    assert_eq!(table.keys_with_text(), 1);
}

#[test]
fn the_key_count_is_named_plus_unnamed() {
    let named = Key::Hash64(hash64(b"synthetic/asset"));
    let texted = Key::Hash64(hash64(b"DiffuseTex"));
    let unnamed = Key::Hash64(0x0000_0000_0000_0002);
    let table = Lut::with_matches(
        Class::Hash64,
        [(named, "synthetic/asset.bin".to_string())],
        [(texted, "DiffuseTex".to_string())],
        [unnamed],
    )
    .unwrap();
    assert_eq!(table.keys(), 3);
    assert_eq!(table.keys_with_text(), 2);
    assert_eq!(table.keys() - table.keys_with_text(), 1);
    assert_eq!(table.named_keys(), 1);
    assert_eq!(table.strings().len(), 1);
    assert_eq!(table.unresolved().len(), 1);
}

#[test]
fn an_unnamed_key_round_trips_in_version_two() {
    let named = hash64(b"synthetic/asset");
    let unnamed = Key::Hash64(0x0000_0000_0000_0001);
    let table = Lut::with_unnamed(
        Class::Hash64,
        [(Key::Hash64(named), "synthetic/asset.bin".to_string())],
        [unnamed, unnamed],
    )
    .unwrap();
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.unresolved_keys(), vec![unnamed]);
    assert_eq!(table.keys(), 2);
    let text = table.to_text();
    assert!(
        text.starts_with("# leonida-forge-lut: 2\n# namespace: hash64\n"),
        "{text}"
    );
    assert!(text.contains("0x0000000000000001\n"), "{text}");
    assert!(!text.contains("0x0000000000000001\t"), "{text}");
    let parsed = lut(&text);
    assert_eq!(parsed.unresolved_keys(), vec![unnamed]);
    assert_eq!(parsed.entries(), table.entries());
    assert_eq!(parsed.to_text(), text);
}

#[test]
fn a_key_that_has_a_name_is_not_written_twice() {
    let hash = hash64(b"synthetic/asset");
    let table = Lut::with_unnamed(
        Class::Hash64,
        [(Key::Hash64(hash), "synthetic/asset.bin".to_string())],
        [Key::Hash64(hash)],
    )
    .unwrap();
    assert!(table.unresolved().is_empty());
    assert!(table.to_text().starts_with("# leonida-forge-lut: 1\n"));
}

#[test]
fn an_unnamed_key_must_use_the_declared_namespace() {
    assert!(
        Lut::with_unnamed(Class::Hash64, [], [Key::Key32(1)]).is_err(),
        "a key32 key cannot be written into a hash64 LUT"
    );
}

#[test]
fn version_one_files_stay_readable_and_are_written_unchanged() {
    let hash = hash64(b"synthetic/asset");
    let text = format!(
        "# leonida-forge-lut: 1\n# namespace: hash64\n\n0x{hash:016X}\tsynthetic/asset.bin\n"
    );
    let parsed = lut(&text);
    assert!(parsed.unresolved().is_empty());
    assert_eq!(parsed.to_text(), text);
}

#[test]
fn applies_namespace_hash_widths() {
    let key = joaat(b"synthetic/asset");
    let text =
        format!("# leonida-forge-lut: 1\n# namespace: key32\n0x{key:08X}\tsynthetic/asset.bin\n");
    let parsed = lut(&text);
    assert_eq!(parsed.namespace(), Class::Key32);
    assert!(parsed.entries()[0].verified);
    let wrong =
        format!("# leonida-forge-lut: 1\n# namespace: key32\n0x{key:016X}\tsynthetic/asset.bin\n");
    assert!(Lut::parse(wrong.as_bytes()).is_err());
}

#[test]
fn builds_a_canonical_lut_from_mappings() {
    let hash = hash64(b"synthetic/asset");
    let built = Lut::new(
        Class::Hash64,
        [
            (Key::Hash64(hash), "synthetic/asset.bin".to_string()),
            (Key::Hash64(hash), "synthetic/asset.bin".to_string()),
        ],
    )
    .unwrap();
    assert_eq!(built.entries().len(), 1);
    assert_eq!(built.duplicates(), 1);
    assert!(built.entries()[0].verified);
    assert!(Lut::new(Class::Key32, [(Key::Hash64(hash), "x".to_string())]).is_err());
}

#[test]
fn comments_and_blank_lines_are_ignored() {
    let hash = hash64(b"synthetic/asset");
    let parsed = lut(&format!(
        "# leonida-forge-lut: 1\n# namespace: hash64\n# note\n\n0x{hash:016X}\tsynthetic/asset.bin\n"
    ));
    assert_eq!(parsed.entries().len(), 1);
}

#[test]
fn a_version_four_file_parses_and_rewrites_without_the_legacy_field() {
    let named = Key::Hash64(hash64(b"DiffuseTex"));
    let string = Key::Hash64(hash64(b"weapon_pistol"));
    let unnamed = Key::Hash64(0x1111_2222_3333_4444);
    let text = format!(
        "# leonida-forge-lut: 4\n# namespace: hash64\n\n\
         0x{:016X}\tDiffuseTex\tname\tstored,literal\n\
         0x{:016X}\tweapon_pistol\tstring\tcandidate\n\
         0x{:016X}\t*\tunnamed\tbaseline\n",
        named.value(),
        string.value(),
        unnamed.value()
    );
    let parsed = Lut::parse(text.as_bytes()).unwrap();
    assert_eq!(parsed.entries().len(), 1);
    assert_eq!(parsed.strings().len(), 1);
    assert_eq!(parsed.unresolved().len(), 1);
    let rewritten = parsed.to_text();
    assert!(
        rewritten.starts_with("# leonida-forge-lut: 3\n"),
        "{rewritten}"
    );
    assert!(!rewritten.contains("stored,literal"), "{rewritten}");
}
