//! Tests for the generated-table format.
//!
//! The artifact is compiled in, so a malformed one is a build defect. These
//! tests mutate valid bytes to prove the reader rejects every structural fault
//! rather than reading past a bound.

use super::*;
use crate::rpf::names::{joaat, table::StringTable};

/// A small source with a filename record, a general text record and a key
/// with no text.
fn sample() -> Vec<u8> {
    let lut = Lut::stems(
        Class::Key32,
        [
            (
                Key::Key32(joaat(b"alpha")),
                "alpha".to_string(),
                Use::FILENAME,
            ),
            (Key::Key32(joaat(b"beta")), "beta".to_string(), Use::TEXT),
            (Key::Key32(0x1234), String::new(), Use::UNKNOWN),
        ],
    )
    .expect("the sample records reproduce their keys");
    encode(&[(Class::Key32, &lut)])
}

fn read(bytes: Vec<u8>) -> Result<Decoded, FormatError> {
    let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
    decode_table(bytes)
}

fn record_offset(index: usize) -> usize {
    HEADER_LEN + SOURCE_LEN + index * RECORD_LEN
}

#[test]
fn the_sample_round_trips_through_the_table() {
    let decoded = read(sample()).expect("the sample decodes");
    assert_eq!(decoded.table.entries().len(), 2);
    assert_eq!(decoded.table.entries()[0].name, "alpha");
    assert_eq!(decoded.table.entries()[0].uses, Use::FILENAME);
    assert_eq!(decoded.table.entries()[1].name, "beta");
    assert_eq!(decoded.table.entries()[1].uses, Use::TEXT);
    assert_eq!(decoded.sources.len(), 1);
    assert_eq!(decoded.sources[0].entries, 3, "the unnamed key is counted");
    assert_eq!(decoded.sources[0].added, 2);
    assert_eq!(decoded.sources[0].verified, 2);
}

#[test]
fn the_sample_source_rebuilds_the_parsed_lut() {
    let bytes = sample();
    let lut = super::decode_source(Box::leak(bytes.into_boxed_slice()), 0).expect("decodes");
    assert_eq!(lut.namespace(), Class::Key32);
    assert_eq!(lut.strings().len(), 2);
    assert_eq!(lut.unresolved().len(), 1);
    assert!(lut.is_stems());
    assert!(lut.to_text().contains("# leonida-forge-lut: 8"));
}

#[test]
fn a_short_or_wrong_header_is_refused() {
    assert!(read(Vec::new()).is_err());
    let mut bytes = sample();
    bytes[0] = 0;
    assert!(read(bytes).is_err(), "magic");
    let mut bytes = sample();
    bytes[8] = 9;
    assert!(read(bytes).is_err(), "version");
    let mut bytes = sample();
    bytes[10] = 1;
    assert!(read(bytes).is_err(), "header flags");
    let mut bytes = sample();
    bytes[12] = 9;
    assert!(read(bytes).is_err(), "too many sources");
    let mut bytes = sample();
    let len = bytes.len() as u32;
    put_u32(&mut bytes, 44, len - 1);
    assert!(read(bytes).is_err(), "declared length");
}

#[test]
fn a_truncated_or_extended_artifact_is_refused() {
    let bytes = sample();
    assert!(read(bytes[..bytes.len() - 1].to_vec()).is_err());
    let mut bytes = sample();
    bytes.push(0);
    assert!(read(bytes).is_err());
}

#[test]
fn a_non_contiguous_section_is_refused() {
    let mut bytes = sample();
    put_u32(&mut bytes, 28, 65);
    assert!(read(bytes).is_err(), "sources offset");
    let mut bytes = sample();
    put_u32(&mut bytes, 32, 113);
    assert!(read(bytes).is_err(), "records offset");
    let mut bytes = sample();
    put_u32(&mut bytes, 40, 200);
    assert!(read(bytes).is_err(), "pool offset");
    let mut bytes = sample();
    put_u32(&mut bytes, 36, 200);
    assert!(read(bytes).is_err(), "reserved offset");
    let mut bytes = sample();
    put_u32(&mut bytes, 20, 1);
    assert!(read(bytes).is_err(), "reserved evidence count");
    let mut bytes = sample();
    put_u32(&mut bytes, HEADER_LEN + 28, 1);
    assert!(read(bytes).is_err(), "reserved source evidence range");
}

#[test]
fn a_source_running_past_the_records_is_refused() {
    let mut bytes = sample();
    put_u32(&mut bytes, HEADER_LEN + 8, 4);
    assert!(read(bytes).is_err(), "entries past the records");
    let mut bytes = sample();
    put_u32(&mut bytes, HEADER_LEN + 4, 1);
    assert!(read(bytes).is_err(), "gap before the first record");
}

#[test]
fn a_record_name_outside_the_pool_is_refused() {
    let mut bytes = sample();
    let at = record_offset(0);
    put_u32(&mut bytes, at + 8, 0xFFFF_FF00);
    assert!(read(bytes).is_err());
    let mut bytes = sample();
    let at = record_offset(0);
    put_u16(&mut bytes, at + 12, 0xFFFF);
    assert!(read(bytes).is_err());
}

#[test]
fn an_unnamed_record_with_text_is_refused() {
    let mut bytes = sample();
    let at = record_offset(2);
    assert_ne!(bytes[at + 16] & UNNAMED, 0, "the sample ends with a key");
    put_u16(&mut bytes, at + 12, 1);
    assert!(read(bytes).is_err());
}

#[test]
fn unknown_flags_uses_and_classes_are_refused() {
    let mut bytes = sample();
    bytes[record_offset(0) + 16] = 0x80;
    assert!(read(bytes).is_err(), "flags");
    let mut bytes = sample();
    bytes[record_offset(0) + 15] = 0x80;
    assert!(read(bytes).is_err(), "uses");
    let mut bytes = sample();
    bytes[record_offset(0) + 14] = 9;
    assert!(read(bytes).is_err(), "class");
}

#[test]
fn a_pool_that_is_not_utf8_is_refused() {
    let mut bytes = sample();
    let pool = get_u32(&bytes, 40) as usize;
    bytes[pool] = 0xFF;
    assert!(read(bytes).is_err());
}

#[test]
fn the_payload_hash_pins_the_write() {
    let bytes = sample();
    let stored = payload_hash(&bytes).expect("a complete header");
    assert_eq!(stored, hash_bytes(&bytes[HEADER_LEN..]));
    let mut changed = bytes.clone();
    let last = changed.len() - 1;
    changed[last] ^= 1;
    assert_ne!(
        payload_hash(&changed),
        Some(hash_bytes(&changed[HEADER_LEN..]))
    );
}

#[test]
fn the_generated_artifact_is_deterministic() {
    assert_eq!(sample(), sample());
}

#[test]
fn a_complete_merge_passes_the_completeness_check() {
    assert!(verify_merge(2, 2).is_ok());
}

#[test]
fn a_missing_merged_entry_fails_the_completeness_check() {
    let error = verify_merge(1, 2).expect_err("a missing entry is a build failure");
    assert!(error.contains("would not reproduce"), "{error}");
}

#[test]
fn duplicate_records_do_not_fail_the_merge() {
    let key = Key::Key32(joaat(b"alpha"));
    let mut table = StringTable::default();
    assert!(table.add(TableEntry {
        name: "alpha".into(),
        uses: Use::FILENAME,
        declared: Some(key),
        context: None,
    }));
    assert!(!table.add(TableEntry {
        name: "alpha".into(),
        uses: Use::TEXT,
        declared: Some(key),
        context: None,
    }));
    assert!(verify_merge(table.entries().len(), 1).is_ok());
}

#[test]
fn an_empty_source_set_is_a_valid_empty_table() {
    let bytes = encode(&[]);
    let decoded = read(bytes).expect("an empty artifact decodes");
    assert!(decoded.table.entries().is_empty());
    assert!(decoded.sources.is_empty());
    assert!(decoded.table == StringTable::default());
}

/// A source whose names belong to native owners and whose keys have roles with
/// no text. The artifact must keep both, and the merged table must keep the
/// owner of every name it holds.
fn contextual_sample() -> Lut {
    let structure = NameContext::structure(0x0000_00AB);
    let enumeration = NameContext::enumeration(0x0000_00CD);
    let hash = |text: &str| crate::schema::hash::identifier_hash(text.as_bytes());
    Lut::stems_with_context(
        Class::Metadata32,
        [
            (
                Key::Metadata32(hash("owner_name")),
                "owner_name".to_string(),
                Use::IDENTIFIER,
                Some(structure),
            ),
            (
                Key::Metadata32(hash("member_value")),
                "member_value".to_string(),
                Use::IDENTIFIER,
                Some(enumeration),
            ),
            (
                Key::Metadata32(hash("global_text")),
                "global_text".to_string(),
                Use::TEXT,
                None,
            ),
            (
                Key::Metadata32(0x0012_3456),
                String::new(),
                Use::TEXT,
                Some(structure),
            ),
            (
                Key::Metadata32(0x0012_3457),
                String::new(),
                Use::IDENTIFIER,
                None,
            ),
        ],
    )
    .expect("the contextual sample reproduces its keys")
}

#[test]
fn a_version_two_artifact_keeps_a_role_less_name_global_and_role_less() {
    let lut = Lut::stems(
        Class::Key32,
        [
            (
                Key::Key32(joaat(b"vehicles.ytd")),
                "vehicles.ytd".to_string(),
                Use::UNKNOWN,
            ),
            (
                Key::Key32(joaat(b"alpha")),
                "alpha".to_string(),
                Use::FILENAME,
            ),
        ],
    )
    .expect("the sample records reproduce their keys");
    let bytes = encode(&[(Class::Key32, &lut)]);
    let decoded =
        super::decode_source(Box::leak(bytes.into_boxed_slice()), 0).expect("the source decodes");
    assert_eq!(decoded.namespace(), Class::Key32);
    let roleless: Vec<&str> = decoded
        .strings()
        .iter()
        .filter(|string| string.uses.is_unknown())
        .map(|string| string.text.as_str())
        .collect();
    assert_eq!(
        roleless,
        ["vehicles.ytd"],
        "the name keeps its absence of a role"
    );
    assert!(
        decoded
            .strings()
            .iter()
            .all(|string| string.uses.is_unknown() || string.context.is_none()),
        "no role-less name claims an owner"
    );
    let text = decoded.to_text();
    assert!(
        text.contains(&format!(
            "{}\tvehicles.ytd\tunknown\n",
            Key::Key32(joaat(b"vehicles.ytd")).canonical()
        )),
        "the text form states the absence of a role: {text:?}"
    );
    let again = Lut::parse(text.as_bytes()).expect("the text form parses");
    assert_eq!(
        again.strings().len(),
        decoded.strings().len(),
        "the text form and the artifact agree"
    );
}

#[test]
fn a_version_two_artifact_keeps_roles_and_contexts() {
    let structure = NameContext::structure(0x0000_00AB);
    let enumeration = NameContext::enumeration(0x0000_00CD);
    let lut = contextual_sample();
    let bytes = encode(&[(Class::Metadata32, &lut)]);

    let decoded = super::decode_source(Box::leak(bytes.clone().into_boxed_slice()), 0)
        .expect("the source decodes");
    assert_eq!(decoded.namespace(), Class::Metadata32);
    assert_eq!(decoded.strings().len(), 3, "three named records");
    let seen: Vec<(&str, Use, Option<NameContext>)> = decoded
        .strings()
        .iter()
        .map(|string| (string.text.as_str(), string.uses, string.context))
        .collect();
    assert!(
        seen.contains(&("owner_name", Use::IDENTIFIER, Some(structure))),
        "a structure field keeps its owner: {seen:?}"
    );
    assert!(
        seen.contains(&("member_value", Use::IDENTIFIER, Some(enumeration))),
        "an enum member keeps its enumeration: {seen:?}"
    );
    assert!(
        seen.contains(&("global_text", Use::TEXT, None)),
        "a global name stays global: {seen:?}"
    );
    assert_eq!(
        decoded.unresolved(),
        [
            Unresolved {
                hash: Key::Metadata32(0x0012_3456),
                uses: Use::TEXT,
                context: Some(structure),
            },
            Unresolved {
                hash: Key::Metadata32(0x0012_3457),
                uses: Use::IDENTIFIER,
                context: None,
            },
        ],
        "an unresolved key keeps the role and the owner it was proved in"
    );
    assert_eq!(
        decoded.unresolved_keys(),
        vec![Key::Metadata32(0x0012_3456), Key::Metadata32(0x0012_3457)],
        "both unresolved keys are listed"
    );

    let table = read(bytes).expect("the merged table decodes");
    assert_eq!(
        table.table.entries().len(),
        3,
        "only the named records enter the lookup table"
    );
    let owner = table
        .table
        .entries()
        .iter()
        .find(|entry| entry.name == "owner_name")
        .expect("the scoped name is in the table");
    assert_eq!(owner.context, Some(structure), "the merged entry keeps it");
    assert_eq!(owner.uses, Use::IDENTIFIER);
    let global = table
        .table
        .entries()
        .iter()
        .find(|entry| entry.name == "global_text")
        .expect("the global name is in the table");
    assert_eq!(global.context, None);
}

/// Rewrites a one-source artifact with 20-byte records, the version 1 layout,
/// so the older reader path stays covered.
fn as_version_one(bytes: &[u8]) -> Vec<u8> {
    let count = get_u32(bytes, 16) as usize;
    let sources_offset = get_u32(bytes, 28) as usize;
    let records_offset = get_u32(bytes, 32) as usize;
    let pool_offset = get_u32(bytes, 40) as usize;
    let sources = &bytes[sources_offset..records_offset];
    let pool = &bytes[pool_offset..];

    let mut out = bytes[..HEADER_LEN].to_vec();
    put_u16(&mut out, 8, VERSION_V1);
    out.extend_from_slice(sources);
    for index in 0..count {
        let at = records_offset + index * RECORD_LEN;
        out.extend_from_slice(&bytes[at..at + RECORD_LEN_V1]);
    }
    let new_records = HEADER_LEN + sources.len();
    let new_pool = new_records + count * RECORD_LEN_V1;
    put_u32(
        &mut out,
        32,
        u32::try_from(new_records).expect("the file fits"),
    );
    put_u32(
        &mut out,
        36,
        u32::try_from(new_pool).expect("the file fits"),
    );
    put_u32(
        &mut out,
        40,
        u32::try_from(new_pool).expect("the file fits"),
    );
    out.extend_from_slice(pool);
    let len = u32::try_from(out.len()).expect("the file fits");
    put_u32(&mut out, 44, len);
    let hash = hash_bytes(&out[HEADER_LEN..]);
    put_u64(&mut out, 48, hash);
    out
}

#[test]
fn a_version_one_artifact_keeps_its_own_rules() {
    let bytes = as_version_one(&sample());
    let decoded = super::decode_source(Box::leak(bytes.clone().into_boxed_slice()), 0)
        .expect("a version one artifact decodes");
    assert_eq!(decoded.strings().len(), 2);
    assert!(
        decoded
            .strings()
            .iter()
            .all(|string| string.context.is_none()),
        "version one has no context"
    );
    assert_eq!(decoded.unresolved().len(), 1);

    // A version one record with no text must stay role-free.
    let mut damaged = bytes;
    let at = HEADER_LEN + SOURCE_LEN + 2 * RECORD_LEN_V1;
    assert_ne!(damaged[at + 16] & UNNAMED, 0, "the sample ends with a key");
    damaged[at + 15] = Use::TEXT.bits();
    assert!(
        read(damaged).is_err(),
        "a version one key with no text cannot state a role"
    );
}

#[test]
fn an_unknown_context_kind_or_an_owner_without_one_is_refused() {
    let lut = contextual_sample();
    let bytes = encode(&[(Class::Metadata32, &lut)]);
    let mut bad_kind = bytes.clone();
    bad_kind[record_offset(0) + 17] = 9;
    assert!(read(bad_kind).is_err(), "an unknown kind is refused");

    // The records follow the parsed order: every named record, then the keys
    // with no text.
    let global = lut
        .strings()
        .iter()
        .position(|string| string.text == "global_text")
        .expect("the global string is in the parsed table");
    let mut stray_owner = bytes;
    let at = record_offset(global);
    assert_eq!(stray_owner[at + 17], CONTEXT_NONE, "the entry is global");
    put_u32(&mut stray_owner, at + 18, 7);
    assert!(
        read(stray_owner).is_err(),
        "an owner without a kind is refused"
    );
}

/// A LUT directory named by `LFORGE_LUT_ROUNDTRIP_DIR` must survive the
/// generated artifact exactly.
///
/// This is how a real export is checked against the runtime path without
/// replacing the bundled tables: every record's role, context, text, key and
/// verification state has to come back unchanged, including the keys with no
/// text, which only the audit reader sees.
#[test]
fn an_external_lut_directory_round_trips_through_the_artifact() {
    let Ok(directory) = std::env::var("LFORGE_LUT_ROUNDTRIP_DIR") else {
        return;
    };
    let directory = std::path::Path::new(&directory);
    for class in Class::ALL {
        let path = directory.join(class.lut_file());
        let original = Lut::read(&path).unwrap_or_else(|err| {
            panic!("cannot read {}: {err}", path.display());
        });
        let bytes = encode(&[(class, &original)]);
        let decoded = super::decode_source(Box::leak(bytes.into_boxed_slice()), 0)
            .expect("the artifact rebuilds the source");
        assert_eq!(
            decoded.namespace(),
            original.namespace(),
            "{}",
            path.display()
        );
        assert_eq!(
            decoded.entries(),
            original.entries(),
            "{} entries",
            path.display()
        );
        assert_eq!(
            decoded.strings(),
            original.strings(),
            "{} strings",
            path.display()
        );
        assert_eq!(
            decoded.unresolved(),
            original.unresolved(),
            "{} unresolved keys",
            path.display()
        );
        assert_eq!(
            decoded.is_stems(),
            original.is_stems(),
            "{} stems flag",
            path.display()
        );
    }
}
