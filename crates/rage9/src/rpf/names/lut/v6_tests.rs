//! The three-column record: `hash<TAB>text<TAB>use`.

use super::*;
use crate::rpf::names::table::normalized_for;
use crate::rpf::names::{Class, Key, Use, hash64, joaat};

fn declarations(namespace: &str) -> String {
    format!("# leonida-forge-lut: 8\n# namespace: {namespace}\n\n")
}

fn parse_namespace(text: &str) -> Lut {
    Lut::parse(text.as_bytes()).expect("the file parses")
}

#[test]
fn one_use_is_written_as_one_word() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
    for uses in [Use::FILENAME, Use::IDENTIFIER, Use::TEXT] {
        let table = Lut::stems(Class::Hash64, [(key, "levels/props/a".to_string(), uses)]).unwrap();
        let text = table.to_text();
        assert!(
            text.contains(&format!("levels/props/a\t{}\n", uses.to_field())),
            "{uses}: {text}"
        );
    }
}

#[test]
fn several_uses_are_written_in_one_fixed_order() {
    let key = Key::Key32(joaat(b"Position"));
    let uses = Use::TEXT.union(Use::IDENTIFIER).union(Use::FILENAME);
    let table = Lut::stems(Class::Key32, [(key, "Position".to_string(), uses)]).unwrap();
    let text = table.to_text();
    assert!(
        text.contains("\tPosition\tfilename,identifier,text\n"),
        "{text}"
    );
}

#[test]
fn an_unknown_use_survives_a_round_trip() {
    let key = Key::Hash64(hash64(b"unclassified"));
    let record = format!("{}\tunclassified\tunknown\n", key.canonical());
    let table = parse_namespace(&(declarations("hash64") + &record));
    assert_eq!(table.strings().len(), 1);
    assert!(table.strings()[0].uses.is_unknown());
    assert_eq!(table.to_text(), declarations("hash64") + &record);
}

#[test]
fn an_unsupported_use_is_refused() {
    let hash = Key::Hash64(0x0000_0000_0000_0001).canonical();
    for use_field in ["name", "file", "Filename", "any", "filename,,text", "1"] {
        let text = format!("{}{hash}\ttext\t{use_field}\n", declarations("hash64"));
        assert!(
            Lut::parse(text.as_bytes()).is_err(),
            "'{use_field}' must be refused"
        );
    }
}

#[test]
fn unknown_never_sits_beside_a_concrete_use() {
    let hash = Key::Hash64(0x0000_0000_0000_0001).canonical();
    for use_field in ["unknown,filename", "filename,unknown", "unknown,text"] {
        let text = format!("{}{hash}\ttext\t{use_field}\n", declarations("hash64"));
        assert!(
            Lut::parse(text.as_bytes()).is_err(),
            "'{use_field}' must be refused"
        );
    }
}

#[test]
fn a_record_needs_a_hash_a_text_and_a_use() {
    let hash = Key::Hash64(hash64(b"levels/props/a")).canonical();
    for record in [
        format!("{hash}\n"),
        format!("{hash}\tlevels/props/a\n"),
        format!("{hash}\tlevels/props/a\tfilename\textra\n"),
    ] {
        let text = declarations("hash64") + &record;
        assert!(Lut::parse(text.as_bytes()).is_err(), "{record}");
    }
}

#[test]
fn a_repeated_text_keeps_every_use_it_arrives_with() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
    let table = Lut::stems(
        Class::Hash64,
        [
            (key, "levels/props/a".to_string(), Use::FILENAME),
            (key, "levels/props/a".to_string(), Use::TEXT),
        ],
    )
    .unwrap();
    assert_eq!(table.strings().len(), 1, "one text is one record");
    assert_eq!(table.strings()[0].uses.to_field(), "filename,text");
    assert_eq!(table.duplicates(), 1);
}

#[test]
fn spellings_that_differ_only_by_hash_folding_share_one_record() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
    let table = Lut::stems(
        Class::Hash64,
        [
            (key, r"Levels\Props\A".to_string(), Use::FILENAME),
            (key, "levels/props/a".to_string(), Use::TEXT),
        ],
    )
    .unwrap();
    assert_eq!(
        table.strings().len(),
        1,
        "one folded spelling is one record"
    );
    assert_eq!(table.strings()[0].uses.to_field(), "filename,text");
    assert_eq!(table.duplicates(), 1);
}

#[test]
fn metadata_spellings_are_not_folded_together() {
    assert_ne!(
        normalized_for(Class::Metadata32, "Position"),
        normalized_for(Class::Metadata32, "position")
    );
    assert_eq!(
        normalized_for(Class::Hash64, "Position"),
        normalized_for(Class::Hash64, "position")
    );
}

#[test]
fn one_key_may_carry_several_texts() {
    let key = Key::Hash64(hash64(b"a/b"));
    let dialogue = "He was a good man.";
    let record = format!(
        "{0}\t{dialogue}\ttext\n{0}\ta/b\tfilename\n",
        key.canonical()
    );
    let table = parse_namespace(&(declarations("hash64") + &record));
    assert_eq!(table.keys(), 1);
    assert_eq!(
        table
            .strings()
            .iter()
            .map(|string| (string.text.as_str(), string.uses.to_field()))
            .collect::<Vec<_>>(),
        [
            ("He was a good man.", "text".to_string()),
            ("a/b", "filename".to_string()),
        ]
        .map(|(text, uses)| (text, uses))
    );
    assert_eq!(table.to_text(), declarations("hash64") + &record);
}

#[test]
fn spaces_inside_a_text_are_preserved() {
    let key = Key::Hash64(hash64(b"two  spaces"));
    let record = format!("{}\ttwo  spaces\ttext\n", key.canonical());
    let table = parse_namespace(&(declarations("hash64") + &record));
    assert_eq!(table.strings()[0].text, "two  spaces");
    assert_eq!(table.to_text(), declarations("hash64") + &record);
}

#[test]
fn crlf_lines_are_accepted() {
    let key = Key::Hash64(hash64(b"levels/props/a")).canonical();
    let text = format!(
        "# leonida-forge-lut: 6\r\n# namespace: hash64\r\n\r\n{key}\tlevels/props/a\tfilename\r\n"
    );
    let table = parse_namespace(&text);
    assert_eq!(table.strings().len(), 1);
    assert_eq!(table.strings()[0].uses, Use::FILENAME);
    // Written back with the file's own line ending, which is `\n`.
    assert_eq!(
        table.to_text(),
        format!(
            "{}# leonida-forge-lut: 8\n# namespace: hash64\n\n{key}\tlevels/props/a\tfilename\n",
            ""
        )
    );
}

#[test]
fn a_canonical_file_round_trips_byte_for_byte() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
    let unresolved = Key::Hash64(0x0000_0000_0000_0002);
    let table = Lut::stems(
        Class::Hash64,
        [
            (key, "levels/props/a".to_string(), Use::FILENAME),
            (unresolved, String::new(), Use::UNKNOWN),
        ],
    )
    .unwrap();
    let text = table.to_text();
    let parsed = Lut::parse(text.as_bytes()).unwrap();
    assert_eq!(parsed.to_text(), text);
    assert_eq!(parsed, table);
}

#[test]
fn a_text_that_does_not_reproduce_its_key_is_not_written() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
    let table = Lut::stems(
        Class::Hash64,
        [(key, "levels/props/other".to_string(), Use::FILENAME)],
    )
    .unwrap();
    assert!(table.strings().is_empty());
    assert!(table.unresolved().is_empty());
    assert_eq!(table.records(), 0);
}

#[test]
fn a_version_six_file_has_no_fourth_record_field() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
    let table = Lut::stems(
        Class::Hash64,
        [(key, "levels/props/a".to_string(), Use::FILENAME)],
    )
    .unwrap();
    let text = table.to_text();
    assert!(text.starts_with(&declarations("hash64")), "{text}");
    for line in text.lines().skip(3) {
        assert_eq!(line.split('\t').count(), 3, "{line}");
    }
}

#[test]
fn a_conflicting_version_declaration_is_refused() {
    let hash = Key::Hash64(hash64(b"levels/props/a")).canonical();
    for text in [
        format!(
            "# leonida-forge-lut: 1\n# namespace: hash64\n{hash}\tlevels/props/a\n\
             # leonida-forge-lut: 6\n"
        ),
        format!(
            "# leonida-forge-lut: 6\n# namespace: hash64\n{hash}\tlevels/props/a\tfilename\n\
             # Leonida marks\n"
        ),
    ] {
        let parsed = Lut::parse(text.as_bytes());
        if text.contains("lut: 1") {
            let Err(LutError::Invalid { message, .. }) = parsed else {
                panic!("two different versions must be refused: {text}");
            };
            assert!(message.contains("declared twice"), "{message}");
        } else {
            assert!(parsed.is_ok(), "a comment is not a declaration");
        }
    }
    // The same version stated twice is not a conflict.
    let text = format!(
        "# leonida-forge-lut: 6\n# namespace: hash64\n{hash}\tlevels/props/a\tfilename\n\
         # leonida-forge-lut: 6\n"
    );
    assert!(Lut::parse(text.as_bytes()).is_ok());
}

#[test]
fn a_key_the_file_calls_both_named_and_unresolved_is_written_once() {
    let key = Key::Hash64(hash64(b"levels/props/a")).canonical();
    let text = format!(
        "{}# leonida-forge-lut: 6\n# namespace: hash64\n\n{key}\tlevels/props/a\tfilename\n{key}\t\t\n",
        ""
    );
    let table = parse_namespace(&text);
    assert_eq!(table.keys(), 1, "a key is named or unresolved, never both");
    assert!(table.unresolved().is_empty());
    assert_eq!(table.duplicates(), 1);
    assert_eq!(table.to_text().matches(&key).count(), 1);
}

#[test]
fn a_text_longer_than_the_former_record_limit_round_trips() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
    let long = format!("levels/props/{}", "a".repeat(5000));
    let table = Lut::stems(
        Class::Hash64,
        [
            (key, "levels/props/a".to_string(), Use::FILENAME),
            (
                Key::Hash64(hash64(long.as_bytes())),
                long.clone(),
                Use::FILENAME,
            ),
        ],
    )
    .unwrap();
    assert_eq!(table.strings().len(), 2);
    assert_eq!(table.rejected(), 0);
    let text = table.to_text();
    assert!(
        text.lines().any(|line| line.len() > 4096),
        "the writer must keep a record above the former line ceiling"
    );
    let parsed = Lut::parse(text.as_bytes()).expect("the writer's output parses");
    assert_eq!(parsed.strings().len(), 2);
    assert!(parsed.strings().iter().any(|record| record.text == long));
}
