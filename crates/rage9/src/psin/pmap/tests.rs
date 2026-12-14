//! Tests for the `PMAP`-family decoder, over synthetic containers only.

use super::*;

/// One field record of a synthetic structure type.
fn field(reference: u32, name: u32, kind: u8, qualifier: u8, offset: u16) -> [u8; 12] {
    let mut record = [0u8; 12];
    record[0..4].copy_from_slice(&reference.to_be_bytes());
    record[4..8].copy_from_slice(&name.to_be_bytes());
    record[8] = kind;
    record[9] = qualifier;
    record[10..12].copy_from_slice(&offset.to_be_bytes());
    record
}

/// A structure type value: header, record size, fields, trailer.
fn structure(id: u32, size: u32, fields: &[[u8; 12]], trailer: u32) -> (u32, Vec<u8>) {
    let mut value = Vec::new();
    value.extend_from_slice(&(fields.len() as u32).to_be_bytes());
    value.extend_from_slice(&size.to_be_bytes());
    for field in fields {
        value.extend_from_slice(field);
    }
    value.extend_from_slice(&trailer.to_be_bytes());
    (id, value)
}

/// An enumeration type value: header and 16-byte member records.
fn enumeration(id: u32, members: &[(u32, u32)]) -> (u32, Vec<u8>) {
    let mut value = Vec::new();
    value.extend_from_slice(&(0x0100_0000u32 | members.len() as u32).to_be_bytes());
    for (name, member) in members {
        value.extend_from_slice(&name.to_be_bytes());
        value.extend_from_slice(&[0; 8]);
        value.extend_from_slice(&member.to_be_bytes());
    }
    (id, value)
}

/// Builds a `PSIN`/`PMAP` payload around `blocks`, `types` and the optional
/// extra section bodies.
fn container(
    blocks: &[(u32, Vec<u8>)],
    types: &[(u32, Vec<u8>)],
    stdn: Option<Vec<u8>>,
    stfn: Option<Vec<u8>>,
    stns: Option<Vec<u8>>,
) -> Vec<u8> {
    let mut presection = vec![0x70u8; 8];
    let mut offsets = Vec::new();
    for (index, (_, data)) in blocks.iter().enumerate() {
        offsets.push((8 + presection.len()) as u32);
        presection.extend_from_slice(data);
        if index + 1 < blocks.len() {
            let absolute = 8 + presection.len();
            presection.resize(absolute.next_multiple_of(16) - 8, 0x70);
        }
    }
    let first = 8 + presection.len();
    let mut payload = b"PSIN".to_vec();
    payload.extend_from_slice(&(first as u32).to_be_bytes());
    payload.extend_from_slice(&presection);

    let mut directory = Vec::new();
    directory.extend_from_slice(&3u32.to_be_bytes());
    directory.extend_from_slice(&0u32.to_be_bytes());
    directory.extend_from_slice(&(blocks.len() as u16).to_be_bytes());
    directory.extend_from_slice(&[0x70; 6]);
    for (index, (id, data)) in blocks.iter().enumerate() {
        directory.extend_from_slice(&id.to_be_bytes());
        directory.extend_from_slice(&offsets[index].to_be_bytes());
        directory.extend_from_slice(&0u32.to_be_bytes());
        directory.extend_from_slice(&(data.len() as u32).to_be_bytes());
    }
    payload.extend_from_slice(&section(b"PMAP", &directory));

    // The count, the pairs, then every value. Each pair's offset is the
    // value's start plus eight.
    let count = types.len();
    let table_end = 4 + 8 * count;
    let mut pairs = Vec::new();
    let mut values = Vec::new();
    for (id, value) in types {
        pairs.push((*id, (table_end + values.len() + 8) as u32));
        values.extend_from_slice(value);
    }
    let mut ps = Vec::new();
    ps.extend_from_slice(&(count as u32).to_be_bytes());
    for (id, offset) in &pairs {
        ps.extend_from_slice(&id.to_be_bytes());
        ps.extend_from_slice(&offset.to_be_bytes());
    }
    ps.extend_from_slice(&values);
    payload.extend_from_slice(&section(b"PSCH", &ps));

    let mut sig = Vec::new();
    for index in 0..count {
        sig.extend_from_slice(&(0xA0u32 + index as u32).to_be_bytes());
    }
    payload.extend_from_slice(&section(b"PSIG", &sig));
    if let Some(body) = stdn {
        payload.extend_from_slice(&section(b"STDN", &body));
    }
    if let Some(body) = stfn {
        payload.extend_from_slice(&section(b"STFN", &body));
    }
    if let Some(body) = stns {
        payload.extend_from_slice(&section(b"STNS", &body));
    }
    payload
}

/// A section: the tag and a big-endian length that includes the header.
fn section(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(tag);
    out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// The name block body: one NUL-terminated string per entry.
fn names(names: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for name in names {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    out
}

/// A name reference word: `(offset << 20) | block`.
fn reference(offset: u32, block: u32) -> u32 {
    (offset << 20) | block
}

/// A two-field structure, an enumeration of two members, and one instance.
fn structure_and_enumeration() -> Vec<u8> {
    // Type 0x100000 is a two-field structure: a 32-bit hash and a flag.
    let ty = structure(
        0x0010_0000,
        5,
        &[
            field(0, 0x0AAA_AAAA, 0x0B, 7, 0),
            field(0, 0x0BBB_BBBB, 0x00, 0, 4),
        ],
        0,
    );
    // Type 0x0F000000 is an enumeration of two members.
    let en = enumeration(0x0F00_0000, &[(0x0AAA_0001, 0), (0x0AAA_0002, 1)]);
    let block = vec![0x11, 0x22, 0x33, 0x44, 0x01];
    container(
        &[(1, names(&["chassis"])), (0x0010_0000, block)],
        &[ty, en],
        None,
        None,
        Some({
            // One table of sixteen zero bytes and zero padding to 16 bytes.
            let mut body = Vec::new();
            body.extend_from_slice(&1u32.to_le_bytes());
            body.extend_from_slice(&0x0101u32.to_le_bytes());
            body.extend_from_slice(&16u32.to_le_bytes());
            body.extend_from_slice(&[0; 16]);
            body.extend_from_slice(&[0; 4]);
            body
        }),
    )
}

#[test]
fn reads_a_structure_an_enumeration_and_their_instances() {
    let payload = structure_and_enumeration();

    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "decoded");
    assert_eq!(document.mode, 3);
    assert_eq!(document.types.len(), 2);
    assert_eq!(document.structure_count(), 1);
    assert_eq!(document.enumeration_count(), 1);
    assert_eq!(document.field_count(), 2);
    assert_eq!(document.enum_member_count(), 2);
    assert_eq!(document.instance_blocks(), 1);
    assert_eq!(document.record_count(), 1);
    assert_eq!(document.types[0].signature, 0xA0);
    assert_eq!(document.types[1].signature, 0xA1);

    let Content::Instances { records, .. } = &document.blocks[1].content else {
        panic!("the block holds records");
    };
    let values: Vec<&Value> = records[0].fields.iter().map(|field| &field.value).collect();
    assert_eq!(values[0], &Value::Hash32(0x1122_3344));
    assert_eq!(values[1], &Value::Bool(true));

    let identifiers = &document.identifiers[0];
    assert_eq!(&identifiers.tag, b"STNS");
    assert!(identifiers.parsed);
    assert_eq!(identifiers.tables.len(), 1);
    assert_eq!(identifiers.tables[0].entries.len(), 1);
}

#[test]
fn a_name_reference_resolves_into_the_name_table() {
    let ty = structure(0x0010_0000, 8, &[field(0, 0x0AAA_AAAA, 0x0B, 2, 0)], 0);
    let mut record = Vec::new();
    record.extend_from_slice(&reference(8, 1).to_be_bytes());
    record.extend_from_slice(&0u32.to_be_bytes());
    let payload = container(
        &[(1, names(&["chassis", "bonnet"])), (0x0010_0000, record)],
        &[ty],
        None,
        None,
        None,
    );
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "decoded");
    let Content::Instances { records, .. } = &document.blocks[1].content else {
        panic!("the block holds records");
    };
    assert_eq!(
        records[0].fields[0].value,
        Value::Name {
            word: reference(8, 1),
            block: 1,
            offset: 8,
            text: Ok("bonnet".to_string()),
        }
    );
    assert_eq!(document.name_reference_counts(), (1, 0));
}

#[test]
fn a_reference_past_the_name_table_is_reported_not_followed() {
    let ty = structure(0x0010_0000, 8, &[field(0, 0x0AAA_AAAA, 0x0B, 2, 0)], 0);
    let mut record = Vec::new();
    record.extend_from_slice(&reference(9, 1).to_be_bytes());
    record.extend_from_slice(&0u32.to_be_bytes());
    let payload = container(
        &[(1, names(&["chassis"])), (0x0010_0000, record)],
        &[ty],
        None,
        None,
        None,
    );
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "decoded");
    let Content::Instances { records, .. } = &document.blocks[1].content else {
        panic!("the block holds records");
    };
    match &records[0].fields[0].value {
        Value::Name { text, .. } => assert_eq!(*text, Err(NameFault::OffsetPastTable)),
        other => panic!("expected a name, got {other:?}"),
    }
    assert_eq!(document.name_reference_counts(), (0, 1));
}

#[test]
fn an_inline_string_needs_its_length_byte() {
    let ty = structure(0x0010_0000, 16, &[field(0, 0x0AAA_AAAA, 0x0B, 3, 0)], 0);
    let mut record = vec![0u8; 16];
    record[..4].copy_from_slice(b"kac_");
    record[15] = 0x80 | 4;
    let payload = container(
        &[(0x0010_0000, record.clone())],
        std::slice::from_ref(&ty),
        None,
        None,
        None,
    );
    let document = decode(&payload).expect("a PMAP document");
    let Content::Instances { records, .. } = &document.blocks[0].content else {
        panic!("the block holds records");
    };
    assert_eq!(records[0].fields[0].value, Value::Text("kac_".to_string()));

    // The same bytes with a wrong length byte stay opaque.
    let mut bad = record;
    bad[15] = 0x80 | 5;
    let bad_payload = container(&[(0x0010_0000, bad)], &[ty], None, None, None);
    let document = decode(&bad_payload).expect("a PMAP document");
    let Content::Instances { records, .. } = &document.blocks[0].content else {
        panic!("the block holds records");
    };
    assert!(matches!(
        records[0].fields[0].value,
        Value::Opaque { width: 16, .. }
    ));
}

#[test]
fn a_block_that_is_not_whole_records_is_partial_and_kept_opaque() {
    let ty = structure(0x0010_0000, 4, &[], 0);
    let payload = container(&[(0x0010_0000, vec![0; 6])], &[ty], None, None, None);
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    assert!(matches!(
        document.blocks[0].content,
        Content::Opaque { reason: Some(_) }
    ));
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("not a whole number"))
    );
}

#[test]
fn a_field_offset_past_the_record_is_reported() {
    let ty = structure(0x0010_0000, 4, &[field(0, 0x0AAA_AAAA, 0x00, 0, 6)], 0);
    let payload = container(&[(0x0010_0000, vec![1, 0, 1, 0])], &[ty], None, None, None);
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("past the 4 byte record"))
    );
}

#[test]
fn a_pair_offset_that_does_not_match_the_walk_stops_the_types() {
    let ty = structure(0x0010_0000, 4, &[], 0);
    let mut payload = container(&[], &[ty], None, None, None);
    // Move the single pair offset by four: the value walk can no longer place
    // the types.
    let first = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let pmap_len = u32::from_be_bytes(payload[first + 4..first + 8].try_into().unwrap()) as usize;
    let psch = first + pmap_len;
    let pair_offset = psch + 8 + 8;
    let stored = u32::from_be_bytes(payload[pair_offset..pair_offset + 4].try_into().unwrap());
    payload[pair_offset..pair_offset + 4].copy_from_slice(&(stored + 4).to_be_bytes());
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    assert!(document.types.is_empty());
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("value walk is at"))
    );
}

#[test]
fn the_record_budget_cuts_a_block_and_reports_it() {
    let ty = structure(0x0010_0000, 1, &[field(0, 0x0AAA_AAAA, 0x00, 0, 0)], 0);
    let payload = container(&[(0x0010_0000, vec![1, 1, 1])], &[ty], None, None, None);
    let document = decode_with(
        &payload,
        Limits {
            records: 2,
            ..Limits::default()
        },
    )
    .expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    assert_eq!(document.record_count(), 2);
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("cut at 2 of 3"))
    );
}

#[test]
fn a_name_table_member_that_is_not_utf8_is_reported() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    let mut table = vec![0xFF, 0xFE, 0];
    table.push(0x41);
    table.push(0);
    let payload = container(
        &[(1, table), (0x0010_0000, vec![0])],
        &[ty],
        None,
        None,
        None,
    );
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    let Content::Names(entries) = &document.blocks[0].content else {
        panic!("the first block is the name table");
    };
    assert_eq!(entries[0].text, Err("not UTF-8".to_string()));
    assert_eq!(entries[1].text, Ok("A".to_string()));
}

#[test]
fn the_identifier_tables_parse_and_keep_their_entries() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    // STDN: two 16-byte identifiers.
    let stdn = vec![0x11; 32];
    // STFN: a count word and one identifier.
    let mut stfn = Vec::new();
    stfn.extend_from_slice(&1u32.to_be_bytes());
    stfn.extend_from_slice(&[0x22; 16]);
    // STNS: two tables, 16 and 32 bytes, and zero padding to 16 bytes.
    let mut stns = Vec::new();
    stns.extend_from_slice(&2u32.to_le_bytes());
    stns.extend_from_slice(&0x0101u32.to_le_bytes());
    stns.extend_from_slice(&16u32.to_le_bytes());
    stns.extend_from_slice(&0x204u32.to_le_bytes());
    stns.extend_from_slice(&32u32.to_le_bytes());
    stns.extend_from_slice(&[0x33; 16]);
    stns.extend_from_slice(&[0x44; 32]);
    stns.extend_from_slice(&[0; 12]);
    let payload = container(
        &[(0x0010_0000, vec![0])],
        &[ty],
        Some(stdn),
        Some(stfn),
        Some(stns),
    );
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "decoded");
    assert_eq!(document.identifiers.len(), 3);
    assert_eq!(document.identifiers[0].tables[0].entries.len(), 2);
    assert_eq!(document.identifiers[1].leading, Some(1));
    assert_eq!(document.identifiers[1].tables[0].entries.len(), 1);
    assert_eq!(document.identifiers[2].tables.len(), 2);
    assert_eq!(document.identifiers[2].tables[0].id, Some(0x204));
    assert_eq!(document.identifiers[2].tables[0].entries.len(), 1);
    assert_eq!(document.identifiers[2].tables[1].entries.len(), 2);
}

#[test]
fn a_payload_of_another_family_is_not_this_document() {
    let payload = container(&[], &[], None, None, None);
    assert!(is_pmap(&payload));
    assert_eq!(decode(b"RBF0").unwrap_err(), Error::NotPsin);
    // A container with no sections has no family to name.
    assert!(matches!(
        decode(b"PSIN\x00\x00\x00\x08").unwrap_err(),
        Error::Invalid(_)
    ));
    // A well-framed container of another family is rejected as such.
    let mut other = payload.clone();
    let first = u32::from_be_bytes(other[4..8].try_into().unwrap()) as usize;
    other[first..first + 4].copy_from_slice(b"ZZZZ");
    assert_eq!(decode(&other).unwrap_err(), Error::NotPmap);
}

#[test]
fn a_block_past_the_payload_is_reported_without_panicking() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    let mut payload = container(&[(0x0010_0000, vec![1, 2])], &[ty], None, None, None);
    // Rewrite the block length in the directory to a value past the payload.
    let first = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let directory = first + 8;
    payload[directory + 0x1C..directory + 0x20].copy_from_slice(&u32::MAX.to_be_bytes());
    let document = decode(&payload).expect("the framing still walks");
    assert_eq!(document.status(), "partial");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("past the"))
    );
}

#[test]
fn a_flag_byte_that_is_not_zero_or_one_keeps_its_bytes() {
    let ty = structure(0x0010_0000, 1, &[field(0, 0x0AAA_AAAA, 0x00, 0, 0)], 0);
    let payload = container(&[(0x0010_0000, vec![2])], &[ty], None, None, None);
    let document = decode(&payload).expect("a PMAP document");
    let Content::Instances { records, .. } = &document.blocks[0].content else {
        panic!("the block holds records");
    };
    assert_eq!(
        records[0].fields[0].value,
        Value::Opaque {
            width: 1,
            bytes: vec![2]
        }
    );
}

#[test]
fn an_inline_string_whose_tail_is_not_zero_keeps_its_bytes() {
    let ty = structure(0x0010_0000, 16, &[field(0, 0x0AAA_AAAA, 0x0B, 3, 0)], 0);
    let mut record = vec![0u8; 16];
    record[..4].copy_from_slice(b"kac_");
    // The marker says four bytes, but byte 4 is not zero, so the terminator and
    // the marker disagree.
    record[4] = b'X';
    record[15] = 0x80 | 4;
    let payload = container(&[(0x0010_0000, record)], &[ty], None, None, None);
    let document = decode(&payload).expect("a PMAP document");
    let Content::Instances { records, .. } = &document.blocks[0].content else {
        panic!("the block holds records");
    };
    assert!(matches!(
        records[0].fields[0].value,
        Value::Opaque { width: 16, .. }
    ));
}

#[test]
fn the_value_budget_bounds_records_times_fields() {
    let ty = structure(
        0x0010_0000,
        2,
        &[
            field(0, 0x0AAA_AAAA, 0x00, 0, 0),
            field(0, 0x0AAA_AAAB, 0x00, 0, 1),
        ],
        0,
    );
    let payload = container(
        &[(0x0010_0000, vec![1, 0, 1, 0, 1, 0])],
        &[ty],
        None,
        None,
        None,
    );
    let document = decode_with(
        &payload,
        Limits {
            nodes: 3,
            ..Limits::default()
        },
    )
    .expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    assert_eq!(document.record_count(), 1);
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("value limit")),
        "{:?}",
        document.issues
    );
}

#[test]
fn a_type_declared_twice_is_reported() {
    let first = structure(0x0010_0000, 1, &[], 0);
    let second = structure(0x0010_0000, 2, &[], 0);
    let payload = container(&[], &[first, second], None, None, None);
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.types.len(), 2);
    assert_eq!(document.status(), "partial");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("declared twice"))
    );
}

#[test]
fn a_duplicate_field_offset_is_reported_and_the_record_stays_decoded() {
    let ty = structure(
        0x0010_0000,
        1,
        &[
            field(0, 0x0AAA_AAAA, 0x00, 0, 0),
            field(0, 0x0AAA_AAAB, 0x00, 0, 0),
        ],
        0,
    );
    let payload = container(&[(0x0010_0000, vec![1])], &[ty], None, None, None);
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "decoded");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("repeats the offset"))
    );
}

#[test]
fn a_name_reference_to_a_missing_or_wrong_block_is_a_fault() {
    let ty = structure(
        0x0010_0000,
        24,
        &[
            field(0, 0x0AAA_AAAA, 0x0B, 2, 0),
            field(0, 0x0AAA_AAAB, 0x0B, 2, 8),
            field(0, 0x0AAA_AAAC, 0x0B, 2, 16),
        ],
        0,
    );
    let mut record = vec![0u8; 24];
    // A null word, a block the directory does not hold, and a block that exists
    // but is not the name table.
    record[..4].copy_from_slice(&0u32.to_be_bytes());
    record[8..12].copy_from_slice(&reference(0, 99).to_be_bytes());
    record[16..20].copy_from_slice(&reference(0, 2).to_be_bytes());
    let payload = container(
        &[
            (1, names(&["chassis"])),
            (0x0010_0000, record),
            (0x0020_0000, vec![0]),
        ],
        &[ty],
        None,
        None,
        None,
    );
    let document = decode(&payload).expect("a PMAP document");
    let Content::Instances { records, .. } = &document.blocks[1].content else {
        panic!("the second block holds records");
    };
    let fault = |index: usize| match &records[0].fields[index].value {
        Value::Name { text, .. } => match text {
            Err(fault) => *fault,
            Ok(text) => panic!("expected a fault, got {text}"),
        },
        other => panic!("expected a name, got {other:?}"),
    };
    assert_eq!(fault(0), NameFault::BlockOutside);
    assert_eq!(fault(1), NameFault::BlockOutside);
    assert_eq!(fault(2), NameFault::NotNameBlock);
}

#[test]
fn a_block_that_starts_inside_the_header_is_reported() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    let mut payload = container(&[(0x0010_0000, vec![1])], &[ty], None, None, None);
    let first = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let directory = first + 8;
    // The first record's offset word; the id word sits four bytes earlier.
    payload[directory + 0x14..directory + 0x18].copy_from_slice(&8u32.to_be_bytes());
    let document = decode(&payload).expect("a PMAP document");
    // A block that overlaps the container header is a boundary fault, not an
    // observation: the document does not claim to have read it.
    assert_eq!(document.status(), "partial");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("inside the container header"))
    );
}

#[test]
fn a_block_offset_off_the_predicted_chain_is_partial() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    // Two blocks: the second one is moved four bytes past where the first
    // block's aligned length places it.
    let mut payload = container(
        &[(1, names(&["chassis"])), (0x0010_0000, vec![1])],
        &[ty],
        None,
        None,
        None,
    );
    let first = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let directory = first + 8;
    // The second record starts at +0x10 in the directory; its offset is the
    // second word.
    let second = directory + 0x10 + 0x10;
    payload[second + 4..second + 8].copy_from_slice(&0x24u32.to_be_bytes());
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("the block lengths place it at")),
        "{:?}",
        document.issues
    );
}

#[test]
fn a_block_whose_id_names_an_enumeration_says_so() {
    let ty = enumeration(0x0010_0000, &[(0x0AAA_AAAA, 1)]);
    let payload = container(&[(0x0010_0000, vec![0, 0])], &[ty], None, None, None);
    let document = decode(&payload).expect("a PMAP document");
    let Content::Opaque { reason } = &document.blocks[0].content else {
        panic!("the block is kept opaque");
    };
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.contains("enumeration"))
    );
    assert_eq!(document.status(), "partial");
}

#[test]
fn a_low_id_block_is_counted_as_unread_without_making_the_document_partial() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    let payload = container(
        &[(2, vec![0xDE, 0xAD]), (0x0010_0000, vec![1])],
        &[ty],
        None,
        None,
        None,
    );
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "decoded");
    assert_eq!(document.unread_blocks(), 1);
    assert!(matches!(
        document.blocks[0].content,
        Content::Opaque { reason: None }
    ));
}

#[test]
fn an_stns_table_that_is_not_whole_identifiers_is_partial() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    let mut stns = Vec::new();
    stns.extend_from_slice(&1u32.to_le_bytes());
    stns.extend_from_slice(&0u32.to_le_bytes());
    stns.extend_from_slice(&20u32.to_le_bytes());
    stns.extend_from_slice(&[0x11; 20]);
    stns.resize(stns.len().next_multiple_of(16), 0);
    let payload = container(&[(0x0010_0000, vec![0])], &[ty], None, None, Some(stns));
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("not a whole number of 16-byte identifiers"))
    );
}

#[test]
fn an_stns_body_with_no_tables_must_be_an_empty_header() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    let mut stns = Vec::new();
    stns.extend_from_slice(&0u32.to_le_bytes());
    stns.extend_from_slice(&0u32.to_le_bytes());
    stns.extend_from_slice(&[0x11; 8]);
    let payload = container(&[(0x0010_0000, vec![0])], &[ty], None, None, Some(stns));
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "partial");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("declares no tables"))
    );
}

#[test]
fn an_stfn_leading_word_is_not_claimed_as_a_count() {
    let ty = structure(0x0010_0000, 1, &[], 0);
    let mut stfn = Vec::new();
    // A word that is not the entry count, then one 16-byte identifier.
    stfn.extend_from_slice(&0x8306_0001u32.to_be_bytes());
    stfn.extend_from_slice(&[0x22; 16]);
    let payload = container(&[(0x0010_0000, vec![0])], &[ty], None, Some(stfn), None);
    let document = decode(&payload).expect("a PMAP document");
    assert_eq!(document.status(), "decoded");
    let identifiers = &document.identifiers[0];
    assert_eq!(identifiers.tag, *b"STFN");
    assert_eq!(identifiers.leading, Some(0x8306_0001));
    assert_eq!(identifiers.tables[0].entries.len(), 1);
}

#[test]
fn malformed_input_never_panics() {
    crate::malformed::sweep("pmap", &structure_and_enumeration(), |bytes| {
        decode(bytes).is_ok_and(|document| document.status() == "decoded")
    });
}
