use super::*;
use crate::rpf::names::{Class, Key, Use, hash64, joaat};

/// A record whose text column is empty states a role and survives a round trip.
#[test]
fn an_empty_text_column_is_an_unresolved_role() {
    let key = Key::Hash64(0x000C_6F4F_u64);
    let table = Lut::stems(Class::Hash64, [(key, String::new(), Use::TEXT)]).unwrap();
    let text = table.to_text();
    assert!(text.starts_with("# leonida-forge-lut: 8\n"), "{text}");
    assert!(
        text.contains(&format!("{}\t\ttext\n", key.canonical())),
        "{text}"
    );
    let parsed = Lut::parse(text.as_bytes()).unwrap();
    assert!(parsed.strings().is_empty());
    assert_eq!(parsed.unresolved_keys(), vec![key]);
    assert_eq!(parsed.unresolved()[0].uses, Use::TEXT);
    assert_eq!(parsed.keys(), 1);
    assert_eq!(parsed.keys_with_text(), 0);
}

/// A key that a name covers in the same role keeps only the name, whatever the
/// order the two arrive in.
#[test]
fn a_name_replaces_the_unresolved_record_of_the_same_role() {
    let key = Key::Hash64(hash64(b"levels/props/a"));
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
                    (key, String::new(), Use::FILENAME)
                }
            })
            .collect();
        let table = Lut::stems(Class::Hash64, records).unwrap();
        assert_eq!(table.strings().len(), 1, "{order:?}");
        assert!(table.unresolved().is_empty(), "{order:?}");
        assert_eq!(table.keys(), 1, "{order:?}");
        let text = table.to_text();
        assert!(
            text.contains("\tlevels/props/a\tfilename,identifier\n"),
            "{order:?}: {text}"
        );
        assert!(!text.contains("\t\tfilename"), "{order:?}: {text}");
    }
}

/// A name in one role never hides an unresolved association in another: this
/// is the zoneName-shaped evidence the native exporter must preserve.
#[test]
fn a_name_does_not_hide_an_unresolved_role_of_the_same_key() {
    let key = Key::Metadata32(crate::schema::identifier_hash(b"zoneName"));
    let table = Lut::stems(
        Class::Metadata32,
        [
            (key, "zoneName".to_string(), Use::IDENTIFIER),
            (key, String::new(), Use::TEXT),
        ],
    )
    .unwrap();
    assert_eq!(table.strings().len(), 1);
    assert_eq!(table.unresolved().len(), 1);
    assert_eq!(table.unresolved()[0].uses, Use::TEXT);
    assert_eq!(table.keys(), 1);
    let text = table.to_text();
    assert!(text.contains("\tzoneName\tidentifier\n"), "{text}");
    assert!(text.contains("\t\ttext\n"), "{text}");
    let parsed = Lut::parse(text.as_bytes()).unwrap();
    assert_eq!(parsed.strings().len(), 1);
    assert_eq!(parsed.unresolved().len(), 1);
    assert_eq!(parsed.unresolved()[0].uses, Use::TEXT);
    assert_eq!(parsed.to_text(), text);
}

/// Several roles on one unresolved key are one record, not one per role.
#[test]
fn an_unresolved_key_keeps_its_whole_role_set() {
    let key = Key::Key32(joaat(b"levels/props/a"));
    let table = Lut::stems(
        Class::Key32,
        [
            (key, String::new(), Use::FILENAME),
            (key, String::new(), Use::TEXT),
        ],
    )
    .unwrap();
    assert_eq!(table.unresolved().len(), 1);
    assert_eq!(table.unresolved()[0].uses, Use::FILENAME.union(Use::TEXT));
    let text = table.to_text();
    assert!(text.contains("\t\tfilename,text\n"), "{text}");
    let parsed = Lut::parse(text.as_bytes()).unwrap();
    assert_eq!(parsed.unresolved()[0].uses, Use::FILENAME.union(Use::TEXT));
    assert_eq!(parsed.to_text(), text);
}

/// An unresolved role keeps the native owner it was proved in.
#[test]
fn an_unresolved_role_keeps_its_context() {
    let key = Key::Metadata32(crate::schema::identifier_hash(b"Position"));
    let context = NameContext::structure(0x1234_5678);
    let table = Lut::stems_with_context(
        Class::Metadata32,
        [(key, String::new(), Use::TEXT, Some(context))],
    )
    .unwrap();
    let text = table.to_text();
    assert!(
        text.contains(&format!(
            "{}\t\ttext\tstructure:0x12345678\n",
            key.canonical()
        )),
        "{text}"
    );
    let parsed = Lut::parse(text.as_bytes()).unwrap();
    assert_eq!(parsed.unresolved()[0].context, Some(context));
    assert_eq!(parsed.to_text(), text);
}

/// A version 8 record needs a roles column; an empty one states nothing.
#[test]
fn a_version_eight_record_without_roles_is_refused() {
    let text = "# leonida-forge-lut: 8\n# namespace: hash64\n0x0000000000000001\t\t\n";
    assert!(Lut::parse(text.as_bytes()).is_err());
}

/// The count of filename names is separate from the count of keys with text.
#[test]
fn named_keys_counts_only_filename_roles() {
    let file = Key::Hash64(hash64(b"levels/props/a"));
    let text = Key::Hash64(hash64(b"DiffuseTex"));
    let table = Lut::stems(
        Class::Hash64,
        [
            (file, "levels/props/a".to_string(), Use::FILENAME),
            (text, "DiffuseTex".to_string(), Use::TEXT),
        ],
    )
    .unwrap();
    assert_eq!(table.named_keys(), 1);
    assert_eq!(table.keys_with_text(), 2);
    assert_eq!(table.keys(), 2);
    assert_eq!(table.records(), 2);
}

/// `unknown` is representable for evidence that establishes no role, but a
/// native-only exporter must not write it. The reader accepts it so a future
/// external-only table stays honest instead of forcing a role.
#[test]
fn an_unknown_role_is_readable_and_stays_unknown() {
    let text = "# leonida-forge-lut: 8\n# namespace: hash64\n\n0x0000000000000001\t\tunknown\n";
    let table = Lut::parse(text.as_bytes()).expect("unknown role");
    assert_eq!(table.unresolved().len(), 1);
    assert!(table.unresolved()[0].uses.is_unknown());
    assert_eq!(table.to_text(), text);
}

/// The version 7 empty-role form is not a version 8 record: version 8 needs a
/// role for an unresolved association.
#[test]
fn version_eight_refuses_the_version_seven_empty_roles_column() {
    let seven = "# leonida-forge-lut: 7\n# namespace: hash64\n0x0000000000000001\t\t\n";
    assert!(Lut::parse(seven.as_bytes()).is_ok());
    let eight = seven.replace("lut: 7", "lut: 8");
    assert!(Lut::parse(eight.as_bytes()).is_err());
}

/// A text role accepts non-ASCII text; the identifier rule is a namespace
/// rule, not a global Unicode ban.
#[test]
fn a_unicode_text_with_its_role_round_trips() {
    let text = "~sl:0.1~我是沒做過這種事啦";
    let key = Key::Key32(joaat(text.as_bytes()));
    let table = Lut::stems(Class::Key32, [(key, text.to_string(), Use::TEXT)]).unwrap();
    let written = table.to_text();
    let parsed = Lut::parse(written.as_bytes()).expect("unicode text");
    assert_eq!(parsed.strings()[0].text, text);
    assert_eq!(parsed.strings()[0].uses, Use::TEXT);
    assert_eq!(parsed.to_text(), written);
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
