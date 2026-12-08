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
