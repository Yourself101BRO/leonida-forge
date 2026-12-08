use super::*;

fn key32(value: u32) -> &'static str {
    Box::leak(format!("0x{value:08X}").into_boxed_str())
}

#[test]
fn version_seven_keeps_a_context_separate_from_global() {
    let value = crate::rpf::names::joaat(b"Position");
    let text = format!(
        "# leonida-forge-lut: 7\n# namespace: key32\n\n{}	Position	identifier\n{}	Rotation	identifier	enumeration:0x12345678\n",
        key32(value),
        key32(value)
    );
    let lut = Lut::parse(text.as_bytes()).expect("v7");
    let records: Vec<(&str, Option<NameContext>)> = lut
        .strings()
        .iter()
        .map(|record| (record.text.as_str(), record.context))
        .collect();
    assert_eq!(
        records,
        vec![
            ("Position", None),
            ("Rotation", Some(NameContext::enumeration(0x1234_5678)))
        ]
    );
    let rewritten = lut.to_text();
    assert!(rewritten.contains("# leonida-forge-lut: 8"));
    assert!(rewritten.contains("enumeration:0x12345678"));
    assert_eq!(
        Lut::parse(rewritten.as_bytes())
            .expect("round trip")
            .to_text(),
        rewritten
    );
}

#[test]
fn a_version_seven_record_without_a_context_is_global() {
    let value = crate::rpf::names::joaat(b"global name");
    let text = format!(
        "# leonida-forge-lut: 7\n# namespace: key32\n\n{}	global name	identifier\n",
        key32(value)
    );
    let lut = Lut::parse(text.as_bytes()).expect("v7");
    assert_eq!(lut.strings()[0].context, None);
    assert!(!lut.to_text().contains("structure:"));
}

#[test]
fn a_context_is_not_parsed_as_global_when_it_is_invalid() {
    let value = crate::rpf::names::joaat(b"Position");
    for context in [
        "structure:1",
        "structure:0x0000000G",
        "archive:0x12345678",
        "structure:0x12345678:extra",
    ] {
        let text = format!(
            "# leonida-forge-lut: 7\n# namespace: key32\n\n{}	Position	identifier	{context}\n",
            key32(value)
        );
        assert!(Lut::parse(text.as_bytes()).is_err(), "{context}");
    }
}

#[test]
fn two_texts_may_share_a_hash_in_different_roles_or_contexts() {
    let a = crate::rpf::names::joaat(b"Position");
    let text = format!(
        "# leonida-forge-lut: 7\n# namespace: key32\n\n{}	Position	identifier	structure:0x00000001\n{}	Rotation	text	structure:0x00000002\n",
        key32(a),
        key32(a)
    );
    let lut = Lut::parse(text.as_bytes()).expect("distinct contexts");
    assert_eq!(lut.strings().len(), 2);
}

#[test]
fn the_same_role_and_context_cannot_hold_two_texts() {
    let value = crate::rpf::names::joaat(b"Position");
    let text = format!(
        "# leonida-forge-lut: 7\n# namespace: key32\n\n{}	Position	identifier	structure:0x00000001\n{}	Rotation	identifier	structure:0x00000001\n",
        key32(value),
        key32(value)
    );
    let error = Lut::parse(text.as_bytes()).expect_err("conflict");
    assert!(
        error.to_string().contains("same role and context"),
        "{error}"
    );
}

#[test]
fn an_unresolved_key_has_no_context() {
    let value = crate::rpf::names::joaat(b"Position");
    let text = format!(
        "# leonida-forge-lut: 7\n# namespace: key32\n\n{}\t\t\n",
        key32(value)
    );
    let lut = Lut::parse(text.as_bytes()).expect("unnamed");
    assert_eq!(
        lut.unresolved_keys(),
        vec![crate::rpf::names::Key::Key32(value)]
    );
    assert_eq!(lut.to_text().matches('\t').count(), 2);
}

#[test]
fn version_six_still_reads_without_a_context() {
    let value = crate::rpf::names::joaat(b"Position");
    let text = format!(
        "# leonida-forge-lut: 6\n# namespace: key32\n\n{}	Position	identifier\n",
        key32(value)
    );
    let lut = Lut::parse(text.as_bytes()).expect("v6");
    assert_eq!(lut.strings()[0].context, None);
    assert!(lut.to_text().starts_with("# leonida-forge-lut: 8"));
}
