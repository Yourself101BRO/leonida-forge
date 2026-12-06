use super::*;
use crate::rpf::names::{Class, Key, Use, hash64, joaat};

/// A record whose text column is empty is a key the table could not name, and
/// it survives a round trip.
#[test]
fn an_empty_text_column_is_an_unresolved_key() {
    let unresolved = Key::Hash64(0x000C_6F4F_u64);
    let table = Lut::stems(Class::Hash64, [(unresolved, String::new(), Use::UNKNOWN)]).unwrap();
    let text = table.to_text();
    assert!(text.starts_with("# leonida-forge-lut: 7\n"), "{text}");
    // Both trailing columns stay, so the line has three fields and two are
    // empty.
    assert!(
        text.contains(&format!("{}\t\t\n", unresolved.canonical())),
        "{text}"
    );
    let parsed = Lut::parse(text.as_bytes()).unwrap();
    assert!(parsed.strings().is_empty());
    assert_eq!(parsed.unnamed(), [unresolved].as_slice());
    assert_eq!(parsed.keys(), 1);
    assert_eq!(parsed.keys_with_text(), 0);
}

/// A key that gains a name keeps only the name: the empty record is dropped
/// rather than left beside it.
#[test]
fn a_name_replaces_the_empty_record_of_its_key() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
    let table = Lut::stems(
        Class::Hash64,
        [
            (key, String::new(), Use::UNKNOWN),
            (key, "levels/props/a".to_string(), Use::FILENAME),
        ],
    )
    .unwrap();
    assert!(table.unnamed().is_empty());
    assert_eq!(table.strings().len(), 1);
    assert_eq!(table.keys(), 1);
    let text = table.to_text();
    assert!(!text.contains("\t\t\n"), "{text}");
}

/// A key keeps its text and never gains an empty record beside it, whatever
/// order the two arrive in.
#[test]
fn a_named_key_is_not_also_written_as_unresolved() {
    let key = Key::Key32(joaat(b"levels/props/a"));
    for order in [[true, false], [false, true]] {
        let records: Vec<(Key, String, Use)> = order
            .into_iter()
            .map(|named| {
                if named {
                    (
                        key,
                        "levels/props/a".to_string(),
                        Use::FILENAME.union(Use::IDENTIFIER),
                    )
                } else {
                    (key, String::new(), Use::UNKNOWN)
                }
            })
            .collect();
        let table = Lut::stems(Class::Key32, records).unwrap();
        assert_eq!(table.strings().len(), 1, "{order:?}");
        assert!(table.unnamed().is_empty(), "{order:?}");
        assert_eq!(table.keys(), 1, "{order:?}");
        let text = table.to_text();
        assert!(
            text.contains("\tlevels/props/a\tfilename,identifier\n"),
            "{order:?}: {text}"
        );
        assert!(!text.contains("\t\t\n"), "{order:?}: {text}");
    }
}

/// A table's file name states its hash function, and two functions never share
/// a file.
#[test]
fn every_namespace_has_its_own_algorithm_name() {
    let names: Vec<&str> = Class::ALL.iter().map(|class| class.lut_file()).collect();
    assert_eq!(
        names,
        [
            "murmur3-x64-128.lut",
            "joaat.lut",
            "joaat-case-sensitive.lut"
        ]
    );
    let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len());
    for name in names {
        assert!(!name.starts_with("rpf9-"), "{name}");
    }
}

/// A metadata identifier is written and validated in its own namespace, and the
/// folded path hash of the same text is a different key in a different file.
#[test]
fn a_metadata_identifier_is_validated_without_folding() {
    let written = crate::schema::identifier_hash(b"Position");
    let folded = joaat(b"Position");
    assert_ne!(written, folded);
    let table = Lut::stems(
        Class::Metadata32,
        [
            (
                Key::Metadata32(written),
                "Position".to_string(),
                Use::IDENTIFIER,
            ),
            (
                Key::Metadata32(folded),
                "Position".to_string(),
                Use::IDENTIFIER,
            ),
        ],
    )
    .unwrap();
    assert_eq!(table.strings().len(), 1, "the folded value is not a match");
    assert_eq!(table.strings()[0].hash, Key::Metadata32(written));
}

/// An unresolved record states no use, so a file that gives it one is
/// contradictory rather than merely unusual.
#[test]
fn an_unresolved_record_may_not_state_a_use() {
    let text = "# leonida-forge-lut: 6\n# namespace: hash64\n0x0000000000000001\t\tfilename\n";
    let Err(LutError::Invalid { line, message }) = Lut::parse(text.as_bytes()) else {
        panic!("an unresolved record with a use must be refused");
    };
    assert_eq!(line, 3);
    assert!(message.contains("cannot state a use"), "{message}");
}

/// A record that carries a text states what the text is for.
#[test]
fn a_version_six_record_with_a_text_must_state_a_use() {
    let text = "# leonida-forge-lut: 6\n# namespace: hash64\n0x0000000000000001\ttext\t\n";
    let Err(LutError::Invalid { line, message }) = Lut::parse(text.as_bytes()) else {
        panic!("a record without a use must be refused");
    };
    assert_eq!(line, 3);
    assert!(message.contains("the use is not"), "{message}");
}
