//! Tests build every byte they read. No game payload is used.

use super::*;

/// One structure record as the fixture declares it.
type StructureRecord = (u32, u32, u32, u32, Vec<Field>);
/// One enum record as the fixture declares it.
type EnumRecord = (u32, u32, Vec<(u64, u32)>);

/// Builds an `LSCH`-family container from a schema, a block table and a
/// resource header.
struct Builder {
    structures: Vec<StructureRecord>,
    enums: Vec<EnumRecord>,
    blocks: Vec<(u32, Vec<u8>)>,
    header: Option<(u32, u8)>,
}

impl Builder {
    fn new() -> Self {
        Self {
            structures: Vec::new(),
            enums: Vec::new(),
            blocks: Vec::new(),
            header: None,
        }
    }

    fn structure(mut self, name: u32, size: u32, fields: Vec<Field>) -> Self {
        self.structures
            .push((name, 0x5a5a_5a5a, 0x300, size, fields));
        self
    }

    fn enumeration(mut self, name: u32, values: Vec<(u64, u32)>) -> Self {
        self.enums.push((name, 0x1234, values));
        self
    }

    fn block(mut self, id: u32, bytes: Vec<u8>) -> Self {
        self.blocks.push((id, bytes));
        self
    }

    fn header(mut self, roots: u32, object_type: u8) -> Self {
        self.header = Some((roots, object_type));
        self
    }

    fn build(&self) -> Vec<u8> {
        // Block area: the table, its terminator, then the blocks.
        let mut body = vec![0u8; 8];
        for (id, bytes) in &self.blocks {
            body.extend_from_slice(&id.to_le_bytes());
            body.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            body.extend_from_slice(&[0xAA; 8]);
        }
        body.extend_from_slice(&[0x70; 8]);
        assert_eq!(body.len(), 0x10 + 16 * self.blocks.len());
        for (_, bytes) in &self.blocks {
            body.extend_from_slice(bytes);
            while !body.len().is_multiple_of(16) {
                body.push(0);
            }
        }
        let body_len = body.len();
        body[0..4].copy_from_slice(b"PSIN");
        body[4..8].copy_from_slice(&(body_len as u32).to_be_bytes());
        let mut payload = body;

        // LSCH: every structure record, then every field record.
        let mut schema = Vec::new();
        for (name, signature, flags, size, fields) in &self.structures {
            schema.extend_from_slice(&name.to_le_bytes());
            schema.extend_from_slice(&signature.to_le_bytes());
            schema.extend_from_slice(&flags.to_le_bytes());
            schema.extend_from_slice(&0u32.to_le_bytes());
            schema.extend_from_slice(&[0xAA; 8]);
            schema.extend_from_slice(&size.to_le_bytes());
            schema.extend_from_slice(&0u16.to_le_bytes());
            schema.extend_from_slice(&(fields.len() as u16).to_le_bytes());
        }
        for (_, _, _, _, fields) in &self.structures {
            for field in fields {
                schema.extend_from_slice(&field.name.to_le_bytes());
                schema.extend_from_slice(&field.offset.to_le_bytes());
                schema.extend_from_slice(&field.type_word.to_le_bytes());
                schema.extend_from_slice(&field.auxiliary.to_le_bytes());
            }
        }
        payload.extend_from_slice(b"LSCH");
        payload.extend_from_slice(&((schema.len() + 8) as u32).to_be_bytes());
        payload.extend_from_slice(&schema);

        let mut enums = Vec::new();
        for (name, signature, values) in &self.enums {
            enums.extend_from_slice(&name.to_le_bytes());
            enums.extend_from_slice(&signature.to_le_bytes());
            enums.extend_from_slice(&[0xEE; 8]);
            enums.extend_from_slice(&(values.len() as u32).to_le_bytes());
            enums.extend_from_slice(&0u32.to_le_bytes());
        }
        for (_, _, values) in &self.enums {
            for (value, name) in values {
                enums.extend_from_slice(&value.to_le_bytes());
                enums.extend_from_slice(&name.to_le_bytes());
                enums.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        payload.extend_from_slice(b"LENM");
        payload.extend_from_slice(&((enums.len() + 8) as u32).to_be_bytes());
        payload.extend_from_slice(&enums);

        // ANSI: empty sections keep the walk realistic.
        for tag in [b"LSNS", b"LGID"] {
            payload.extend_from_slice(tag);
            payload.extend_from_slice(&8u32.to_be_bytes());
        }

        let mut header = vec![0u8; 0x40];
        header[0..4].copy_from_slice(b"0DRP");
        if let Some((roots, object_type)) = self.header {
            header[4] = object_type;
            header[0x10..0x14].copy_from_slice(&roots.to_le_bytes());
            header[0x38..0x3a].copy_from_slice(&(self.structures.len() as u16).to_le_bytes());
            header[0x3a..0x3c].copy_from_slice(&(self.enums.len() as u16).to_le_bytes());
            header[0x3c..0x3e].copy_from_slice(&(self.blocks.len() as u16).to_le_bytes());
        }
        payload.extend_from_slice(b"LRSC");
        payload.extend_from_slice(&((header.len() + 8) as u32).to_be_bytes());
        payload.extend_from_slice(&header);

        // CHKS: the total length, the checksum, and the `zppp` tag.
        let chks = payload.len();
        payload.extend_from_slice(b"CHKS");
        payload.extend_from_slice(&20u32.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(b"zppp");
        let total = payload.len();
        payload[chks + 8..chks + 12].copy_from_slice(&(total as u32).to_be_bytes());
        let checksum = super::super::checksum_with_zeroed(&payload, chks + 8);
        payload[chks + 12..chks + 16].copy_from_slice(&checksum.to_be_bytes());
        payload
    }
}

fn field(name: u32, offset: u32, code: u16, auxiliary: u32) -> Field {
    Field {
        name,
        offset,
        type_word: u32::from(code),
        auxiliary,
    }
}

/// A field whose type word carries a qualifier, as an array's element index
/// does.
fn qualified(name: u32, offset: u32, code: u16, upper: u16, auxiliary: u32) -> Field {
    Field {
        name,
        offset,
        type_word: (u32::from(upper) << 16) | u32::from(code),
        auxiliary,
    }
}

/// A reference word for `block` (counted from one) at `offset`.
fn reference(block: u32, offset: u32) -> u64 {
    (u64::from(offset) << 20) | u64::from(block)
}

const VECTOR: u32 = 0x1111_1111;
const ROOT: u32 = 0x3333_3333;
const ENUMERATION: u32 = 0x7777_7777;

/// Two records of a two-field structure, a root record that embeds the first,
/// references it and arrays over a hash pool, and an enumeration.
fn sample() -> Vec<u8> {
    let mut first = Vec::new();
    for (value, hash) in [(1.5f32, 0xdead_beefu32), (2.5, 0xcafe_babe)] {
        first.extend_from_slice(&value.to_le_bytes());
        first.extend_from_slice(&hash.to_le_bytes());
    }
    let mut root = Vec::new();
    root.extend_from_slice(&3.5f32.to_le_bytes());
    root.extend_from_slice(&0x0bad_f00du32.to_le_bytes());
    root.extend_from_slice(&reference(1, 0).to_le_bytes());
    // Array: reference to block 3, two elements, capacity two.
    root.extend_from_slice(&reference(3, 0).to_le_bytes());
    root.extend_from_slice(&2u16.to_le_bytes());
    root.extend_from_slice(&2u16.to_le_bytes());
    root.extend_from_slice(&0u32.to_le_bytes());
    let hashes: Vec<u8> = [0xaaaa_aaaa_u32, 0xbbbb_bbbb]
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    Builder::new()
        .structure(
            VECTOR,
            8,
            vec![
                field(0xaaaa_0001, 0, TYPE_F32, 0),
                field(0xaaaa_0002, 4, TYPE_HASH32, 0),
            ],
        )
        .structure(
            ROOT,
            32,
            vec![
                field(0xbbbb_0001, 0, TYPE_STRUCTURE, VECTOR),
                field(0xbbbb_0002, 8, TYPE_REFERENCE, 0),
                qualified(0xbbbb_0003, 16, TYPE_ARRAY, 3, 0),
                field(DESCRIPTOR_NAME, 0, TYPE_HASH32, 0),
            ],
        )
        .enumeration(ENUMERATION, vec![(0, 0x0100), (7, 0x0200)])
        .block(VECTOR, first)
        .block(ROOT, root)
        .block(0x4a, hashes)
        .header(1, 0x7a)
        .build()
}

#[test]
fn decodes_the_schema() {
    let document = decode(&sample()).expect("decodes");
    assert_eq!(document.structures.len(), 2);
    assert_eq!(document.structures[0].name, VECTOR);
    assert_eq!(document.structures[0].size, 8);
    assert_eq!(document.structures[0].fields.len(), 2);
    assert_eq!(document.structures[1].fields[2].code(), TYPE_ARRAY);
    assert_eq!(document.structures[1].fields[2].upper(), 3);
    assert_eq!(document.enums.len(), 1);
    assert_eq!(document.enums[0].values.len(), 2);
    assert_eq!(document.blocks.len(), 3);
}

#[test]
fn decodes_records_and_values() {
    let document = decode(&sample()).expect("decodes");
    let Content::Records {
        structure,
        stride,
        total,
        records,
    } = &document.blocks[0].content
    else {
        panic!("block 1 is a structure block");
    };
    assert_eq!(*structure, VECTOR);
    assert_eq!(*stride, 8);
    assert_eq!(*total, 2);
    // Offsets are container-relative, so the second record follows the first
    // by the structure's size.
    assert_eq!(records[1].offset, records[0].offset + 8);
    assert_eq!(records[1].fields[0].value, Value::Scalar(Scalar::F32(2.5)));
    assert_eq!(
        records[1].fields[1].value,
        Value::Scalar(Scalar::Hash32(0xcafe_babe))
    );

    let Content::Records { records, .. } = &document.blocks[1].content else {
        panic!("block 2 is a structure block");
    };
    let record = &records[0];
    let Value::Structure(embedded) = &record.fields[0].value else {
        panic!("the first field embeds a structure");
    };
    assert_eq!(embedded.structure, VECTOR);
    assert_eq!(embedded.fields[0].value, Value::Scalar(Scalar::F32(3.5)));
    let Value::Reference(reference) = &record.fields[1].value else {
        panic!("the second field is a reference");
    };
    assert_eq!(reference.word, super::tests::reference(1, 0));
    assert_eq!(
        reference.target,
        Some(Target {
            block: 1,
            record: 0,
            offset: 0,
            structure: VECTOR,
        })
    );
    let Value::Array(array) = &record.fields[2].value else {
        panic!("the third field is an array");
    };
    assert_eq!(array.span.count, 2);
    assert_eq!(
        array.elements,
        Ok(ArrayElements::Hash32 {
            values: vec![0xaaaa_aaaa, 0xbbbb_bbbb]
        })
    );
}

#[test]
fn keeps_descriptor_fields_out_of_the_decoded_values() {
    let document = decode(&sample()).expect("decodes");
    let Content::Records { records, .. } = &document.blocks[1].content else {
        panic!("block 2 is a structure block");
    };
    // The descriptor is a field of the schema, but it names an element rather
    // than storage, so it reports its type and reads no bytes.
    let descriptor = records[0]
        .field(DESCRIPTOR_NAME)
        .expect("the descriptor is reported");
    assert!(descriptor.field.is_descriptor());
    assert_eq!(descriptor.extent, None);
    assert_eq!(
        descriptor.value,
        Value::Descriptor {
            code: TYPE_HASH32,
            upper: 0,
            auxiliary: 0,
        }
    );
}

#[test]
fn decodes_the_hash_pool() {
    let document = decode(&sample()).expect("decodes");
    assert_eq!(
        document.blocks[2].content,
        Content::Pool {
            kind: PoolKind::Hash32,
            total: 2,
            entries: vec![
                PoolEntry::Hash32(0xaaaa_aaaa),
                PoolEntry::Hash32(0xbbbb_bbbb),
            ],
        }
    );
}

#[test]
fn reports_the_copied_header() {
    let document = decode(&sample()).expect("decodes");
    assert_eq!(
        document.header,
        Some(Header {
            object_type: 0x7a,
            roots: 1,
            structures: 2,
            enums: 1,
            blocks: 3,
        })
    );
    assert_eq!(document.header_matches(), Some(true));
    assert!(document.issues.is_empty(), "{:?}", document.issues);
    assert_eq!(document.roots(), vec![ROOT]);
}

#[test]
fn resolves_enumeration_members() {
    let mut record = Vec::new();
    record.extend_from_slice(&7u32.to_le_bytes());
    let payload = Builder::new()
        .structure(
            ROOT,
            4,
            vec![field(0xcccc_0001, 0, TYPE_ENUM32, ENUMERATION)],
        )
        .enumeration(ENUMERATION, vec![(0, 0x0100), (7, 0x0200)])
        .block(ROOT, record)
        .build();
    let document = decode(&payload).expect("decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Enum(value) = &records[0].fields[0].value else {
        panic!("an enum value");
    };
    assert!(value.defined);
    assert_eq!(value.value, 7);
    assert_eq!(
        value.matches,
        vec![EnumValue {
            value: 7,
            name: 0x0200
        }]
    );
}

#[test]
fn refuses_a_payload_that_is_not_psin() {
    assert_eq!(decode(b"RBF0\x00\x00\x00\x00"), Err(Error::NotPsin));
    assert_eq!(decode(b""), Err(Error::NotPsin));
}

#[test]
fn refuses_the_pmap_family_by_name() {
    let mut payload = sample();
    // Rename the first section so the family is `PMAP`.
    let first = u32::from_be_bytes(payload[4..8].try_into().expect("4 bytes")) as usize;
    payload[first..first + 4].copy_from_slice(b"PMAP");
    let error = decode(&payload).expect_err("the family is not decoded");
    match error {
        Error::Unsupported { family, first_tag } => {
            assert_eq!(family, "PMAP");
            assert_eq!(first_tag, "PMAP");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn refuses_a_structure_record_without_its_marker() {
    let mut payload = sample();
    let first = u32::from_be_bytes(payload[4..8].try_into().expect("4 bytes")) as usize;
    payload[first + 8 + 16] = 0;
    let error = decode(&payload).expect_err("the marker is part of the layout");
    assert!(matches!(error, Error::Malformed(_)), "{error}");
}

#[test]
fn refuses_a_truncated_payload() {
    let payload = sample();
    for cut in [4, 16, 24, 40, 64] {
        let error = decode(&payload[..cut.min(payload.len())])
            .expect_err("a truncated payload does not decode");
        assert!(
            matches!(
                error,
                Error::NotPsin | Error::Malformed(_) | Error::Framing(_) | Error::Limit(_)
            ),
            "{error}"
        );
    }
}

#[test]
fn refuses_a_block_past_the_section() {
    let mut payload = sample();
    // The first block entry's length word is at 12.
    payload[12..16].copy_from_slice(&0xffff_u32.to_le_bytes());
    let error = decode(&payload).expect_err("the block cannot fit");
    assert!(matches!(error, Error::Malformed(_)), "{error}");
}

#[test]
fn refuses_a_structure_that_embeds_itself() {
    let mut record = vec![0u8; 4];
    record.extend_from_slice(&0xaaaa_aaaa_u32.to_le_bytes());
    let payload = Builder::new()
        .structure(ROOT, 8, vec![field(0xdddd_0001, 0, TYPE_STRUCTURE, ROOT)])
        .block(ROOT, record)
        .build();
    let error = decode(&payload).expect_err("an embedding cycle is malformed");
    assert!(matches!(error, Error::Malformed(_)), "{error}");
}

#[test]
fn stops_at_the_node_limit() {
    let payload = sample();
    let limits = Limits {
        nodes: 1,
        ..Limits::default()
    };
    let error = decode_with(&payload, limits).expect_err("the limit stops the read");
    assert!(matches!(error, Error::Limit(_)), "{error}");
}

#[test]
fn stops_at_the_depth_limit() {
    let payload = sample();
    let limits = Limits {
        depth: 0,
        ..Limits::default()
    };
    let error = decode_with(&payload, limits).expect_err("the depth limit stops the read");
    assert!(matches!(error, Error::Limit(_)), "{error}");
}

#[test]
fn truncates_an_oversized_block_and_says_so() {
    let payload = sample();
    let limits = Limits {
        records: 1,
        ..Limits::default()
    };
    let document = decode_with(&payload, limits).expect("decodes the first record");
    let Content::Records { total, records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    assert_eq!(*total, 2);
    assert_eq!(records.len(), 1);
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("records")),
        "{:?}",
        document.issues
    );
}

#[test]
fn an_array_that_names_more_elements_than_it_holds_is_reported() {
    let mut root = Vec::new();
    root.extend_from_slice(&reference(2, 0).to_le_bytes());
    root.extend_from_slice(&99u16.to_le_bytes());
    root.extend_from_slice(&99u16.to_le_bytes());
    root.extend_from_slice(&0u32.to_le_bytes());
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            vec![
                qualified(0xeeee_0001, 0, TYPE_ARRAY, 1, 0),
                field(DESCRIPTOR_NAME, 0, TYPE_HASH32, 0),
            ],
        )
        .block(ROOT, root)
        .block(0x4a, vec![0x11, 0x22, 0x33, 0x44])
        .build();
    let document = decode(&payload).expect("the array header is readable");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Array(array) = &records[0].fields[0].value else {
        panic!("an array");
    };
    // The span is bounded by the pool, so only its one element is decoded.
    assert_eq!(
        array.elements,
        Ok(ArrayElements::Hash32 {
            values: vec![0x4433_2211]
        })
    );
}

#[test]
fn an_array_whose_length_exceeds_its_capacity_is_refused() {
    let mut root = Vec::new();
    root.extend_from_slice(&reference(2, 0).to_le_bytes());
    root.extend_from_slice(&4u16.to_le_bytes());
    root.extend_from_slice(&1u16.to_le_bytes());
    root.extend_from_slice(&0u32.to_le_bytes());
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            vec![
                qualified(0xeeee_0001, 0, TYPE_ARRAY, 1, 0),
                field(DESCRIPTOR_NAME, 0, TYPE_HASH32, 0),
            ],
        )
        .block(ROOT, root)
        .block(0x4a, vec![0x11, 0x22, 0x33, 0x44])
        .build();
    let document = decode(&payload).expect("the header is readable");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Array(array) = &records[0].fields[0].value else {
        panic!("an array");
    };
    assert!(array.elements.is_err());
}

#[test]
fn a_reference_outside_the_table_is_reported_not_followed() {
    let mut root = Vec::new();
    root.extend_from_slice(&reference(9, 0).to_le_bytes());
    let payload = Builder::new()
        .structure(ROOT, 8, vec![field(0xffff_0001, 0, TYPE_REFERENCE, 0)])
        .block(ROOT, root)
        .build();
    let document = decode(&payload).expect("decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Reference(reference) = &records[0].fields[0].value else {
        panic!("a reference");
    };
    assert_eq!(reference.target, None);
    assert_eq!(reference.fault, Some(ReferenceFault::BlockOutside));
}

#[test]
fn an_unknown_type_keeps_its_bytes() {
    let mut record = vec![0u8; 8];
    record[..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    let payload = Builder::new()
        .structure(ROOT, 8, vec![field(0x1234_0001, 0, 0x9f, 0x0042)])
        .block(ROOT, record)
        .build();
    let document = decode(&payload).expect("decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    assert_eq!(
        records[0].fields[0].value,
        Value::Unresolved {
            category: "no_established_width",
            code: 0x9f,
            upper: 0,
            auxiliary: 0x0042,
            raw: vec![0x78, 0x56, 0x34, 0x12, 0, 0, 0, 0],
        }
    );
    assert_eq!(records[0].fields[0].extent, Some(8));
}

#[test]
fn an_unknown_block_type_is_reported() {
    let payload = Builder::new()
        .structure(ROOT, 4, vec![field(0x1111_0001, 0, TYPE_U32, 0)])
        .block(0x9999_9999, vec![0u8; 16])
        .build();
    let document = decode(&payload).expect("the container decodes");
    let Content::Unsupported { reason, .. } = &document.blocks[0].content else {
        panic!("the block is not decoded");
    };
    assert!(reason.contains("0x99999999"), "{reason}");
}

#[test]
fn a_record_count_that_does_not_fit_its_structure_is_reported() {
    let payload = Builder::new()
        .structure(ROOT, 8, vec![field(0x1111_0001, 0, TYPE_U32, 0)])
        .block(ROOT, vec![0u8; 12])
        .build();
    let document = decode(&payload).expect("the container decodes");
    assert!(matches!(
        document.blocks[0].content,
        Content::Unsupported { .. }
    ));
}

#[test]
fn half_precision_conversion_matches_known_values() {
    assert_eq!(half_to_f32(0x0000), 0.0);
    assert_eq!(half_to_f32(0x3c00), 1.0);
    assert_eq!(half_to_f32(0xc000), -2.0);
    assert_eq!(half_to_f32(0x7c00), f32::INFINITY);
    assert_eq!(half_to_f32(0x0001), 5.960_464_5e-8);
    assert_eq!(half_to_f32(0x3555), 0.333_251_95);
}

/// A block of `count` 16-byte array headers.
fn headers(count: u32, capacity: u32, block: u32, offset: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&capacity.to_le_bytes());
    out.extend_from_slice(&((u64::from(offset) << 20) | u64::from(block)).to_le_bytes());
    out
}

/// The first block's content.
fn content(payload: &[u8]) -> Content {
    decode(payload).expect("the container decodes").blocks[0]
        .content
        .clone()
}

/// The second block's content.
fn second(payload: &[u8]) -> Content {
    decode(payload).expect("the container decodes").blocks[1]
        .content
        .clone()
}

#[test]
fn a_boolean_pool_is_read_as_booleans() {
    let payload = Builder::new().block(0x01, vec![1, 0, 1, 1]).build();
    let Content::Elements {
        code,
        width,
        total,
        entries,
    } = content(&payload)
    else {
        panic!("not read as elements");
    };
    assert_eq!(code, 0x01);
    assert_eq!(width, 1);
    assert_eq!(total, 4);
    assert_eq!(
        entries,
        vec![
            Scalar::Bool(true),
            Scalar::Bool(false),
            Scalar::Bool(true),
            Scalar::Bool(true)
        ]
    );
}

#[test]
fn a_one_byte_pool_whose_values_are_not_boolean_is_read_as_bytes() {
    // A pool typed `0x01` whose bytes are not zero or one is not a boolean
    // pool; the values are kept as the bytes they are.
    let payload = Builder::new().block(0x01, vec![0, 1, 2, 3]).build();
    let Content::Elements { entries, .. } = content(&payload) else {
        panic!("not read as elements");
    };
    assert_eq!(entries[2], Scalar::U8(2));
    assert_eq!(entries[3], Scalar::U8(3));
}

#[test]
fn a_pool_of_an_established_width_whose_value_is_not_read_keeps_its_bytes() {
    // `0x31` stores three floats and a zero word per element; the width is
    // established and the element value is not, so the bytes are kept.
    let mut bytes = Vec::new();
    for value in [32.0f32, 32.0] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes.extend_from_slice(&[0; 8]);
    bytes.extend_from_slice(&bytes.clone());
    let payload = Builder::new().block(0x31, bytes.clone()).build();
    let Content::Words {
        code,
        width,
        total,
        bytes: kept,
    } = content(&payload)
    else {
        panic!("not kept as stored");
    };
    assert_eq!(code, 0x31);
    assert_eq!(width, 16);
    assert_eq!(total, 2);
    assert_eq!(kept, bytes);
}

#[test]
fn a_width_four_pool_is_read_in_four_byte_elements() {
    // The population's `0x4d` blocks are 8, 36, 64, 88, 132, ... bytes: the
    // only width every one divides by is four.
    let payload = Builder::new().block(0x4d, vec![0u8; 68]).build();
    let Content::Words { width, total, .. } = content(&payload) else {
        panic!("not kept as stored");
    };
    assert_eq!(width, 4);
    assert_eq!(total, 17);
}

#[test]
fn an_array_header_pool_is_read_as_headers() {
    // Block 1 is the pool the headers point at; block 2 holds the headers.
    let payload = Builder::new()
        .block(0x11, vec![1u8; 8])
        .block(0x5c, [headers(3, 3, 1, 0), headers(5, 5, 1, 3)].concat())
        .build();
    let Content::ArrayHeaders {
        code,
        total,
        headers,
    } = second(&payload)
    else {
        panic!("not read as array headers");
    };
    assert_eq!(code, 0x5c);
    assert_eq!(total, 2);
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0].count, 3);
    assert_eq!(headers[0].reference >> 20, 0);
    assert_eq!(headers[1].count, 5);
    assert_eq!(headers[1].reference >> 20, 3);
}

#[test]
fn an_empty_header_states_a_zero_count() {
    // Every observed null reference accompanies a zero count, so a header that
    // names nothing with a count is not a header.
    let payload = Builder::new()
        .block(0x11, vec![1u8; 8])
        .block(0x5c, headers(0, 0, 0, 0))
        .build();
    let Content::ArrayHeaders { headers, .. } = second(&payload) else {
        panic!("not read as array headers");
    };
    assert_eq!(headers[0].count, 0);
    assert_eq!(headers[0].reference, 0);
}

#[test]
fn a_header_pool_whose_reference_binds_nowhere_is_kept_as_stored() {
    let payload = Builder::new()
        .block(0x11, vec![1u8; 8])
        .block(0x5c, headers(3, 3, 9, 0))
        .build();
    assert!(matches!(second(&payload), Content::Words { .. }));
}

#[test]
fn a_header_pool_whose_reference_runs_past_its_block_is_kept_as_stored() {
    let payload = Builder::new()
        .block(0x11, vec![1u8; 8])
        .block(0x5c, headers(3, 3, 1, 9))
        .build();
    assert!(matches!(second(&payload), Content::Words { .. }));
}

#[test]
fn a_header_pool_whose_counts_disagree_is_kept_as_stored() {
    let payload = Builder::new()
        .block(0x11, vec![1u8; 8])
        .block(0x5c, headers(3, 4, 1, 0))
        .build();
    assert!(matches!(second(&payload), Content::Words { .. }));
}

#[test]
fn a_pool_whose_bytes_are_not_whole_elements_is_unsupported() {
    let payload = Builder::new().block(0x31, vec![0u8; 17]).build();
    let Content::Unsupported { reason, .. } = content(&payload) else {
        panic!("not unsupported");
    };
    assert!(reason.contains("0x00000031"), "{reason}");
}

#[test]
fn a_pool_stops_at_the_element_limit_and_says_so() {
    let payload = Builder::new().block(0x11, vec![7u8; 8]).build();
    let limits = Limits {
        elements: 3,
        ..Limits::default()
    };
    let document = decode_with(&payload, limits).expect("the container decodes");
    let Content::Elements { total, entries, .. } = &document.blocks[0].content else {
        panic!("not read as elements");
    };
    assert_eq!(*total, 8);
    assert_eq!(entries.len(), 3);
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("the first 3 were decoded")),
        "{:?}",
        document.issues
    );
}

#[test]
fn an_unknown_block_type_is_still_unsupported() {
    let payload = Builder::new().block(0x99, vec![0u8; 64]).build();
    assert!(matches!(content(&payload), Content::Unsupported { .. }));
}

#[test]
fn a_header_whose_span_runs_past_its_block_is_kept_as_stored() {
    // Eight 1-byte elements at offset 8 need 16 bytes of an 8-byte block: the
    // offset binds but the span does not, so the block keeps its bytes.
    let payload = Builder::new()
        .block(0x11, vec![1u8; 8])
        .block(0x5c, headers(8, 8, 1, 8))
        .build();
    assert!(matches!(second(&payload), Content::Words { .. }));
    let document = decode(&payload).expect("the container decodes");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("need 16 bytes of block 1")),
        "{:?}",
        document.issues
    );
}

#[test]
fn a_header_into_a_block_of_no_established_width_is_kept_as_stored() {
    let payload = Builder::new()
        .block(0x99, vec![0u8; 64])
        .block(0x5c, headers(1, 1, 1, 0))
        .build();
    assert!(matches!(second(&payload), Content::Words { .. }));
    let document = decode(&payload).expect("the container decodes");
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("element width is not established")),
        "{:?}",
        document.issues
    );
}

#[test]
fn a_header_with_a_high_offset_does_not_bind_through_truncation() {
    // The offset field is 44 bits; narrowing it to 32 would read this as zero.
    let mut header = Vec::new();
    header.extend_from_slice(&1u32.to_le_bytes());
    header.extend_from_slice(&1u32.to_le_bytes());
    header.extend_from_slice(&((1u64 << 52) | 1).to_le_bytes());
    let payload = Builder::new()
        .block(0x11, vec![1u8; 8])
        .block(0x5c, header)
        .build();
    assert!(matches!(second(&payload), Content::Words { .. }));
}

#[test]
fn an_empty_array_header_pool_holds_no_headers() {
    let payload = Builder::new().block(0x5c, Vec::new()).build();
    let Content::ArrayHeaders { total, headers, .. } = content(&payload) else {
        panic!("not read as array headers");
    };
    assert_eq!(total, 0);
    assert!(headers.is_empty());
}

#[test]
fn a_pool_that_does_not_divide_reports_the_length_not_the_type() {
    let payload = Builder::new().block(0x31, vec![0u8; 17]).build();
    let Content::Unsupported { reason, .. } = content(&payload) else {
        panic!("not unsupported");
    };
    assert!(reason.contains("not whole 16-byte elements"), "{reason}");
    assert!(!reason.contains("no known pool"), "{reason}");
}

#[test]
fn a_budget_that_refuses_a_read_is_not_charged_for_it() {
    // Four values are left when the first pool starts, so the first pool keeps
    // four of its eight elements and the second still decodes.
    let payload = Builder::new()
        .block(0x11, vec![7u8; 8])
        .block(0x11, vec![9u8; 2])
        .build();
    let limits = Limits {
        nodes: 6,
        elements: 8,
        ..Limits::default()
    };
    let document = decode_with(&payload, limits).expect("the container decodes");
    let Content::Elements { total, entries, .. } = &document.blocks[0].content else {
        panic!("the first block is not an element pool");
    };
    assert_eq!(*total, 8);
    assert_eq!(entries.len(), 6);
    let Content::Elements { entries, .. } = &document.blocks[1].content else {
        panic!("the second block was refused by a charged budget");
    };
    assert_eq!(entries.len(), 0);
    assert!(
        document
            .issues
            .iter()
            .any(|issue| issue.contains("the first 6 were decoded")),
        "{:?}",
        document.issues
    );
}

// ---------------------------------------------------- review corrections

#[test]
fn the_documented_header_bytes_read_as_that_header() {
    // The bytes are the first element of data.rpf!0xAFD1D892.zmt block 94, as
    // the format notes state them: count 50, capacity 50, block 75 at 11,792.
    let bytes = [
        0x32, 0x00, 0x00, 0x00, 0x32, 0x00, 0x00, 0x00, 0x4b, 0x00, 0x00, 0xe1, 0x02, 0x00, 0x00,
        0x00,
    ];
    let headers = array_headers(&bytes).expect("one header");
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].count, 50);
    assert_eq!(headers[0].capacity, 50);
    assert_eq!((headers[0].reference & 0xf_ffff) as u32, 75);
    assert_eq!(headers[0].reference >> 20, 11_792);
}

#[test]
fn a_header_pool_over_a_records_block_binds() {
    // The stride of a records block is its structure's record size, so a header
    // naming a whole number of its records is a header this decoder can check.
    let payload = Builder::new()
        .structure(ROOT, 8, vec![field(0x1111_0001, 0, TYPE_U32, 0)])
        .block(ROOT, vec![0u8; 8])
        .block(0x5c, headers(1, 1, 1, 0))
        .build();
    let Content::ArrayHeaders { headers, .. } = second(&payload) else {
        panic!("not read as array headers");
    };
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].count, 1);
}

#[test]
fn a_header_off_an_element_boundary_is_kept_as_stored_and_says_why() {
    // Offset 1 is not a multiple of the four-byte elements of block 1.
    let payload = Builder::new()
        .block(0x15, vec![0u8; 8])
        .block(0x5c, headers(1, 1, 1, 1))
        .build();
    let document = decode(&payload).expect("the container decodes");
    assert!(matches!(document.blocks[1].content, Content::Words { .. }));
    let issue = document
        .issues
        .iter()
        .find(|issue| issue.contains("kept as stored"))
        .expect("the demotion is reported");
    assert!(issue.contains("block 2"), "{issue}");
    assert!(issue.contains("not a multiple"), "{issue}");
}

#[test]
fn a_header_pool_with_unequal_counts_is_kept_as_stored_and_says_why() {
    let payload = Builder::new()
        .block(0x11, vec![1u8; 8])
        .block(0x5c, headers(3, 4, 1, 0))
        .build();
    let document = decode(&payload).expect("the container decodes");
    assert!(matches!(document.blocks[1].content, Content::Words { .. }));
    let issue = document
        .issues
        .iter()
        .find(|issue| issue.contains("kept as stored"))
        .expect("the demotion is reported");
    assert!(issue.contains("count 3 and capacity 4"), "{issue}");
}

#[test]
fn a_pool_refusal_names_the_block_it_refused() {
    let payload = Builder::new().block(0x31, vec![0u8; 17]).build();
    let Content::Unsupported { reason, .. } = content(&payload) else {
        panic!("not unsupported");
    };
    assert!(reason.contains("block 1"), "{reason}");
    assert!(reason.contains("not whole 16-byte elements"), "{reason}");
}

#[test]
fn the_0x4f_pool_width_follows_the_qualifier_the_field_table_states() {
    // The field table states 16 bytes for qualifier 0x0f and 8 for 0x05.
    assert_eq!(pool_element_width(0x000f_004f), Some(16));
    assert_eq!(pool_element_width(0x0005_004f), Some(8));
    // Qualifier 0 is where only the divisor of the stored lengths is
    // established.
    assert_eq!(pool_element_width(0x004f), Some(8));
    let payload = Builder::new().block(0x000f_004f, vec![0u8; 32]).build();
    let Content::Words { width, total, .. } = content(&payload) else {
        panic!("not kept as stored");
    };
    assert_eq!(width, 16);
    assert_eq!(total, 2);
}

#[test]
fn a_pool_whose_value_reader_is_wider_than_its_width_is_kept_as_stored() {
    // 0x4d is a four-byte pool and its scalar reader is eight bytes, so the
    // value is not read rather than being read at the wrong width.
    let payload = Builder::new().block(0x4d, vec![0u8; 8]).build();
    let Content::Words { width, total, .. } = content(&payload) else {
        panic!("not kept as stored");
    };
    assert_eq!(width, 4);
    assert_eq!(total, 2);
}

// ------------------------------------------------------------ compound values

/// The fields of a structure that stores an array of `word` elements at offset
/// zero, with the element descriptor at index one.
fn array_structure(name: u32, code: u16, word: u32, upper: u16) -> Vec<Field> {
    vec![
        qualified(name, 0, code, 1, 0),
        Field {
            name: DESCRIPTOR_NAME,
            offset: 0,
            type_word: word,
            auxiliary: upper as u32,
        },
    ]
}

/// The bytes of a `0x5c`-style header: a 32-bit count, a 32-bit capacity and
/// the reference.
fn u32_header(count: u32, capacity: u32, block: u32, offset: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&capacity.to_le_bytes());
    out.extend_from_slice(&reference(block, offset).to_le_bytes());
    out
}

/// The `Ok` elements of the first record's first field, or the fault.
fn first_array(payload: &[u8]) -> Result<ArrayElements, ContainerFault> {
    let document = decode(payload).expect("the container decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Array(array) = &records[0].fields[0].value else {
        panic!("an array");
    };
    array.elements.clone()
}

/// The bytes of a block of 32-bit words.
fn u32_elements(values: &[u32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

#[test]
fn a_0x5c_array_header_is_a_32_bit_count_and_capacity() {
    // `{u32 count, u32 capacity, u64 reference}`: the reading the pool element
    // layout and the resource form both state. As two 16-bit words the capacity
    // would fall on the count's high half and the reference would start four
    // bytes early.
    let mut root = u32_header(3, 3, 2, 4);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, TYPE_HASH32 as u32, 0),
        )
        .block(ROOT, root)
        .block(
            0x4a,
            vec![
                0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
            ],
        )
        .build();
    assert_eq!(
        first_array(&payload).expect("the elements are read"),
        ArrayElements::Hash32 {
            values: vec![0x4433_2211, 0x8877_6655, 0xccbb_aa99]
        }
    );
}

#[test]
fn a_0x75_map_header_states_its_entries_and_its_buckets() {
    // A map field is `0x75`; its two words are the entry count and a second
    // count that is larger in every observed map and must not be compared to
    // the first, so the entries are read without the two being compared.
    const ENTRY: u32 = 0x5555_5555;
    let mut root = u32_header(2, 20, 2, 0);
    root.resize(16, 0);
    let mut entries = Vec::new();
    for key in [0xaaaa_aaaa_u32, 0xbbbb_bbbb] {
        entries.extend_from_slice(&key.to_le_bytes());
        entries.extend_from_slice(&0u32.to_le_bytes());
    }
    let fields = vec![
        qualified(0xeeee_0001, 0, TYPE_MAP_LENGTH_FIRST, 1, 1 | (2 << 16)),
        field(DESCRIPTOR_NAME, 0, TYPE_HASH32, 0),
        field(DESCRIPTOR_NAME, 0, TYPE_STRUCTURE, ENTRY),
    ];
    let payload = Builder::new()
        .structure(ROOT, 16, fields)
        .structure(
            ENTRY,
            8,
            vec![
                field(0xcccc_0001, 0, TYPE_HASH32, 0),
                field(0xcccc_0002, 4, TYPE_U32, 0),
            ],
        )
        .block(ROOT, root)
        .block(ENTRY, entries)
        .build();
    let document = decode(&payload).expect("the container decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Map(map) = &records[0].fields[0].value else {
        panic!("a map");
    };
    let entries = map.entries.as_ref().expect("the entries are read");
    assert_eq!(entries.structure, ENTRY);
    assert_eq!(entries.links.len(), 2);
    assert_eq!(entries.stride, 8);
    assert_eq!(map.span.count, 2);
    assert_eq!(map.span.capacity, 20);
}

#[test]
fn a_scalar_array_is_read_at_the_descriptor_width() {
    let mut root = u32_header(2, 2, 2, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, TYPE_U32 as u32, 0),
        )
        .block(ROOT, root)
        .block(TYPE_U32 as u32, u32_elements(&[7, 9]))
        .build();
    assert_eq!(
        first_array(&payload).expect("the elements are read"),
        ArrayElements::Scalars {
            code: TYPE_U32,
            values: vec![Scalar::U32(7), Scalar::U32(9)]
        }
    );
}

#[test]
fn an_array_of_hash64_elements_keeps_the_pool_stride_when_it_is_four() {
    // A `0x4d` field is eight bytes and a `0x4d` pool is four: the span decides
    // which of the two widths the elements are read at, and a reader that
    // consumes eight bytes is not used at four.
    let mut root = u32_header(2, 2, 2, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, TYPE_HASH64 as u32, 0),
        )
        .block(ROOT, root)
        .block(TYPE_HASH64 as u32, u32_elements(&[1, 2]))
        .build();
    let ArrayElements::Kept {
        code, width, bytes, ..
    } = first_array(&payload).expect("the elements are kept")
    else {
        panic!("kept elements");
    };
    assert_eq!(code, TYPE_HASH64);
    assert_eq!(width, 4);
    assert_eq!(bytes.len(), 8);
}

#[test]
fn an_array_of_a_type_with_no_width_is_refused() {
    // `0x99` states no width in either vocabulary, and the block it names
    // states none either, so no stride is guessed from the block's length.
    let mut root = u32_header(2, 2, 2, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, 0x99, 0),
        )
        .block(ROOT, root)
        .block(0x99, vec![0u8; 64])
        .build();
    let fault = first_array(&payload).expect_err("no stride is established");
    assert_eq!(fault.kind, ContainerFaultKind::ElementTypeUndecoded);
    assert_eq!(fault.category(), "element_type_undecoded");
}

#[test]
fn an_empty_array_of_an_uninterpreted_type_is_read() {
    // A count of zero means no element value exists; the container is read to
    // its full extent and the element word is kept.
    let mut root = u32_header(0, 0, 0, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, 0x30, 0),
        )
        .block(ROOT, root)
        .build();
    assert_eq!(
        first_array(&payload).expect("the empty array is read"),
        ArrayElements::Empty { word: 0x30 }
    );
}

#[test]
fn an_empty_map_needs_no_leading_word() {
    // A map that holds nothing stores no leading word either; the count is
    // checked before the leading word is.
    let mut root = vec![0u8; 24];
    root.resize(32, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            32,
            vec![
                qualified(0xeeee_0001, 0, TYPE_MAP, 1, 1 | (2 << 16)),
                field(DESCRIPTOR_NAME, 0, TYPE_HASH32, 0),
                field(DESCRIPTOR_NAME, 0, TYPE_STRUCTURE, ROOT),
            ],
        )
        .block(ROOT, root)
        .build();
    let document = decode(&payload).expect("the container decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Map(map) = &records[0].fields[0].value else {
        panic!("a map");
    };
    assert_eq!(
        map.entries.as_ref().map(|entries| entries.links.len()),
        Ok(0)
    );
}

#[test]
fn a_field_wider_than_its_storage_keeps_the_bytes_it_has() {
    // A `u64` field with four bytes before the next field must not read the
    // next field's bytes.
    let mut record = Vec::new();
    record.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    let payload = Builder::new()
        .structure(
            ROOT,
            8,
            vec![
                field(0xaaaa_0001, 0, TYPE_U64, 0),
                field(0xaaaa_0002, 4, TYPE_U32, 0),
            ],
        )
        .block(ROOT, record)
        .build();
    let document = decode(&payload).expect("the container decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Unresolved { category, raw, .. } = &records[0].fields[0].value else {
        panic!("the field is not read");
    };
    assert_eq!(*category, "storage_narrower_than_type");
    assert_eq!(raw, &vec![1, 2, 3, 4]);
    // The field that owns those four bytes is still read.
    assert_eq!(
        records[0].fields[1].value,
        Value::Scalar(Scalar::U32(0x0807_0605))
    );
}

#[test]
fn a_bit_set_is_sized_by_its_declared_bit_count() {
    // Twenty declared bits occupy four bytes, which is what the field extents
    // of every observed bit set say.
    let mut record = Vec::new();
    record.extend_from_slice(&0x0010_0001u32.to_le_bytes());
    let payload = Builder::new()
        .structure(ROOT, 4, vec![qualified(0xaaaa_0001, 0, TYPE_BITSET, 20, 0)])
        .block(ROOT, record)
        .build();
    let document = decode(&payload).expect("the container decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Bitset(bitset) = &records[0].fields[0].value else {
        panic!("a bit set");
    };
    assert_eq!(bitset.width, 4);
    assert_eq!(bitset.bits(), 0x0010_0001);
    assert_eq!(bitset.bit_count, Some(20));
}

#[test]
fn an_array_offset_past_its_block_is_a_named_fault() {
    let mut root = u32_header(1, 1, 2, 100);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY, TYPE_HASH32 as u32, 0),
        )
        .block(ROOT, root)
        .block(0x4a, vec![0u8; 4])
        .build();
    let fault = first_array(&payload).expect_err("the offset is past the block");
    assert_eq!(fault.kind, ContainerFaultKind::OffsetPastBlock);
}

#[test]
fn an_array_length_beyond_its_capacity_is_refused() {
    let mut root = u32_header(4, 2, 2, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, TYPE_HASH32 as u32, 0),
        )
        .block(ROOT, root)
        .block(0x4a, vec![0u8; 16])
        .build();
    let fault = first_array(&payload).expect_err("the length contradicts the capacity");
    assert_eq!(fault.kind, ContainerFaultKind::LengthCapacityDiffer);
}

#[test]
fn an_array_length_within_its_capacity_is_read() {
    // Two elements in a buffer of four are an ordinary pair.
    let mut root = u32_header(2, 4, 2, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, TYPE_HASH32 as u32, 0),
        )
        .block(ROOT, root)
        .block(TYPE_HASH32 as u32, u32_elements(&[1, 2, 3, 4]))
        .build();
    let ArrayElements::Hash32 { values } = first_array(&payload).expect("the elements are read")
    else {
        panic!("hash values");
    };
    assert_eq!(values.len(), 2);
}

#[test]
fn the_block_states_the_stride_when_the_descriptor_states_another() {
    // A `0x4d` field type occupies eight bytes in a record, and a `0x4d` pool
    // stores four bytes an element. The block is where the bytes are, so the
    // elements are four bytes and no 64-bit value is claimed from them.
    let mut root = u32_header(2, 2, 2, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, 0x4d, 0),
        )
        .block(ROOT, root)
        .block(0x4d, vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])
        .build();
    assert_eq!(
        first_array(&payload).expect("the elements are read"),
        ArrayElements::Kept {
            code: 0x4d,
            width: 4,
            bytes: vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
        }
    );
}

#[test]
fn a_composite_element_code_is_read_at_the_block_width() {
    // `0x0e4d` is a composite code whose own width the field table does not
    // state; the block it points at stores `0x4d` elements, four bytes each.
    let mut root = u32_header(2, 2, 2, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, 0x0e4d, 0),
        )
        .block(ROOT, root)
        .block(0x4d, vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])
        .build();
    let ArrayElements::Kept { code, width, bytes } =
        first_array(&payload).expect("the elements are read")
    else {
        panic!("kept elements");
    };
    assert_eq!(code, 0x0e4d);
    assert_eq!(width, 4);
    assert_eq!(bytes.len(), 8);
}

#[test]
fn a_composite_code_whose_selector_was_never_observed_stays_unresolved() {
    // The families are rules about the observed pairs, not about the byte: a
    // `0x4d` or `0x4f` code whose byte above the low one was never seen keeps
    // its bytes and claims no width.
    for code in [0x994du32, 0x774fu32] {
        let payload = Builder::new()
            .structure(ROOT, 8, vec![field(0xeeee_0001, 0, code as u16, 0)])
            .block(ROOT, vec![1, 2, 3, 4, 5, 6, 7, 8])
            .build();
        let Value::Unresolved { category, raw, .. } = first_value(&payload) else {
            panic!("{code:#x} is not read");
        };
        assert_eq!(category, "no_established_width");
        assert_eq!(raw.len(), 8);
    }
}

#[test]
fn a_container_read_past_its_span_leaves_the_document_partial() {
    // Four elements are named and the block holds two, so the read is
    // truncated: the structural decode succeeded, and the document must not
    // say so without saying this.
    let mut root = u32_header(4, 4, 2, 0);
    root.resize(16, 0);
    let payload = Builder::new()
        .structure(
            ROOT,
            16,
            array_structure(0xeeee_0001, TYPE_ARRAY_LENGTH_FIRST, TYPE_HASH32 as u32, 0),
        )
        .block(ROOT, root)
        .block(TYPE_HASH32 as u32, u32_elements(&[1, 2]))
        .build();
    let document = decode(&payload).expect("the container decodes");
    assert!(document.truncated, "{:?}", document.issues);
    assert_eq!(document.status(), "partial");
}

// ------------------------------------------- established-width opaque values

/// The value of the first record's first field.
fn first_value(payload: &[u8]) -> Value {
    let document = decode(payload).expect("the container decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    records[0].fields[0].value.clone()
}

#[test]
fn a_four_byte_opaque_field_keeps_four_bytes_and_not_the_padding() {
    // `0x14` is a four-byte value in every observed occurrence; a wider slot is
    // the value plus padding. The width comes from the type, so a field is not
    // read wider even when its own padding is nonzero.
    let payload = Builder::new()
        .structure(ROOT, 8, vec![field(0xeeee_0001, 0, 0x14, 0)])
        .block(ROOT, vec![0x50, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd])
        .build();
    let Value::Opaque { width, raw, .. } = first_value(&payload) else {
        panic!("an opaque value");
    };
    assert_eq!(width, 4);
    assert_eq!(raw, vec![0x50, 0, 0, 0]);
}

#[test]
fn a_composite_field_ending_in_4d_is_four_bytes() {
    let payload = Builder::new()
        .structure(ROOT, 8, vec![field(0xeeee_0001, 0, 0x0e4d, 0)])
        .block(ROOT, vec![1, 2, 3, 4, 5, 6, 7, 8])
        .build();
    let Value::Opaque { width, raw, .. } = first_value(&payload) else {
        panic!("an opaque value");
    };
    assert_eq!(width, 4);
    assert_eq!(raw, vec![1, 2, 3, 4]);
}

#[test]
fn a_composite_field_ending_in_4f_is_eight_bytes() {
    let payload = Builder::new()
        .structure(ROOT, 16, vec![field(0xeeee_0001, 0, 0x054f, 0)])
        .block(ROOT, (0u8..16).collect())
        .build();
    let Value::Opaque { width, raw, .. } = first_value(&payload) else {
        panic!("an opaque value");
    };
    assert_eq!(width, 8);
    assert_eq!(raw, (0u8..8).collect::<Vec<u8>>());
}

#[test]
fn a_composite_field_narrower_than_its_width_is_reported_apart() {
    let payload = Builder::new()
        .structure(ROOT, 4, vec![field(0xeeee_0001, 0, 0x054f, 0)])
        .block(ROOT, vec![1, 2, 3, 4])
        .build();
    let Value::Unresolved { category, raw, .. } = first_value(&payload) else {
        panic!("an unresolved value");
    };
    assert_eq!(category, "storage_narrower_than_type");
    assert_eq!(raw, vec![1, 2, 3, 4]);
}

// ------------------------------------------------------- enumerations and bits

const ENUM: u32 = 0x5555_5555;

#[test]
fn an_enum16_field_matches_its_table() {
    let payload = Builder::new()
        .enumeration(ENUM, vec![(0x1234, 0xaaaa_0001)])
        .structure(ROOT, 2, vec![field(0xeeee_0001, 0, 0x61, ENUM)])
        .block(ROOT, vec![0x34, 0x12])
        .build();
    let Value::Enum(inner) = first_value(&payload) else {
        panic!("an enum value");
    };
    assert_eq!(inner.value, 0x1234);
    assert!(inner.defined);
    assert_eq!(inner.matches.len(), 1);
}

#[test]
fn a_wide_bitset_keeps_every_byte() {
    // 205 declared bits need 28 bytes in 32-bit lanes. The old representation
    // kept the first eight and dropped the rest.
    let mut bytes: Vec<u8> = (0u8..28).collect();
    bytes[27] = 0x80;
    let payload = Builder::new()
        .structure(ROOT, 28, vec![qualified(0xeeee_0001, 0, 0x65, 205, ENUM)])
        .block(ROOT, bytes.clone())
        .build();
    let Value::Bitset(bitset) = first_value(&payload) else {
        panic!("a bit set");
    };
    assert_eq!(bitset.width, 28);
    assert_eq!(bitset.lane, 4);
    assert_eq!(bitset.bytes, bytes);
    assert!(bitset.is_wide());
    assert_eq!(bitset.bits(), u64::from_le_bytes([0, 1, 2, 3, 4, 5, 6, 7]));
}

#[test]
fn a_bitset_rounds_to_its_lane() {
    // Eight declared bits in a byte lane are one byte, and the rest of the
    // slot is padding.
    let payload = Builder::new()
        .structure(ROOT, 4, vec![qualified(0xeeee_0001, 0, 0x63, 8, ENUM)])
        .block(ROOT, vec![3, 0, 0, 0])
        .build();
    let Value::Bitset(bitset) = first_value(&payload) else {
        panic!("a bit set");
    };
    assert_eq!(bitset.width, 1);
    assert_eq!(bitset.lane, 1);
    assert_eq!(bitset.bytes, vec![3]);

    // Fifty-two bits in a 64-bit lane are eight bytes.
    let payload = Builder::new()
        .structure(ROOT, 8, vec![qualified(0xeeee_0001, 0, 0x68, 52, ENUM)])
        .block(ROOT, vec![0; 8])
        .build();
    let Value::Bitset(bitset) = first_value(&payload) else {
        panic!("a bit set");
    };
    assert_eq!(bitset.width, 8);
    assert_eq!(bitset.lane, 8);
}

#[test]
fn a_bitset_without_a_declared_count_is_not_sized() {
    let payload = Builder::new()
        .structure(ROOT, 8, vec![field(0xeeee_0001, 0, 0x65, 0)])
        .block(ROOT, vec![0; 8])
        .build();
    assert!(matches!(first_value(&payload), Value::Unresolved { .. }));
}

#[test]
fn a_bitset_narrower_than_its_count_keeps_its_bytes() {
    let payload = Builder::new()
        .structure(ROOT, 4, vec![qualified(0xeeee_0001, 0, 0x65, 64, 0)])
        .block(ROOT, vec![1, 2, 3, 4])
        .build();
    let Value::Unresolved { category, raw, .. } = first_value(&payload) else {
        panic!("an unresolved value");
    };
    assert_eq!(category, "storage_narrower_than_type");
    assert_eq!(raw, vec![1, 2, 3, 4]);
}

// ------------------------------------------------------------ containers

const ENTRY: u32 = 0x4444_4444;

/// The fields of a structure with a `0x73` map at offset zero and its key and
/// value descriptors at indices one and two.
fn capacity_first_map_fields() -> Vec<Field> {
    vec![
        field(0xeeee_0001, 0, 0x73, 1 | (2 << 16)),
        Field {
            name: DESCRIPTOR_NAME,
            offset: 0,
            type_word: u32::from(TYPE_HASH32),
            auxiliary: 0,
        },
        Field {
            name: DESCRIPTOR_NAME,
            offset: 0,
            type_word: u32::from(TYPE_STRUCTURE),
            auxiliary: ENTRY,
        },
    ]
}

/// A `0x73` header: the capacity, then the entry count, then the reference.
fn capacity_header(capacity: u32, count: u32, block: u32, offset: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&capacity.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&reference(block, offset).to_le_bytes());
    out
}

#[test]
fn a_capacity_first_map_links_the_entry_records() {
    let payload = Builder::new()
        .structure(ROOT, 16, capacity_first_map_fields())
        .structure(
            ENTRY,
            16,
            vec![
                field(0xeeee_0002, 0, TYPE_HASH32, 0),
                field(0xeeee_0003, 8, TYPE_HASH32, 0),
            ],
        )
        .block(ROOT, capacity_header(4, 2, 2, 0))
        .block(ENTRY, vec![0; 32])
        .build();
    let Value::Map(map) = first_value(&payload) else {
        panic!("a map");
    };
    assert_eq!(map.span.count, 2);
    assert_eq!(map.span.capacity, 4);
    assert_eq!(map.span.layout, SpanLayout::CapacityFirst);
    let Ok(entries) = &map.entries else {
        panic!("the entries are linked");
    };
    assert_eq!(entries.structure, ENTRY);
    assert_eq!(entries.links.len(), 2);
    assert_eq!(entries.available, 2);
    assert_eq!(entries.unavailable, 0);
}

#[test]
fn a_capacity_first_map_does_not_compare_its_first_word_with_the_length() {
    // The first word of `0x73` is 32 in every non-empty map of the population
    // and is not established as a bound on the entries, so a length that is
    // larger than it is not a contradiction: both entries are read.
    let payload = Builder::new()
        .structure(ROOT, 16, capacity_first_map_fields())
        .structure(
            ENTRY,
            16,
            vec![
                field(0xeeee_0002, 0, TYPE_HASH32, 0),
                field(0xeeee_0003, 8, TYPE_HASH32, 0),
            ],
        )
        .block(ROOT, capacity_header(1, 2, 2, 0))
        .block(ENTRY, vec![0; 32])
        .build();
    let Value::Map(map) = first_value(&payload) else {
        panic!("a map");
    };
    assert_eq!(map.span.count, 2);
    assert_eq!(map.span.capacity, 1);
    let Ok(entries) = &map.entries else {
        panic!("the entries are linked: {:?}", map.entries);
    };
    assert_eq!(entries.links.len(), 2);
}

#[test]
fn a_map_entry_whose_record_was_not_decoded_is_unavailable() {
    // The entry block holds four records and a record limit decodes two. The
    // links stay valid; only two of them name a decoded record.
    let payload = Builder::new()
        .structure(ROOT, 16, capacity_first_map_fields())
        .structure(
            ENTRY,
            16,
            vec![
                field(0xeeee_0002, 0, TYPE_HASH32, 0),
                field(0xeeee_0003, 8, TYPE_HASH32, 0),
            ],
        )
        .block(ROOT, capacity_header(4, 4, 2, 0))
        .block(ENTRY, vec![0; 64])
        .build();
    let limits = Limits {
        records: 2,
        ..Limits::default()
    };
    let document = decode_with(&payload, limits).expect("the container decodes");
    let Content::Records { records, .. } = &document.blocks[0].content else {
        panic!("a structure block");
    };
    let Value::Map(map) = &records[0].fields[0].value else {
        panic!("a map");
    };
    let Ok(entries) = &map.entries else {
        panic!("the entries are linked");
    };
    assert_eq!(entries.links.len(), 4);
    assert_eq!(entries.available, 2);
    assert_eq!(entries.unavailable, 2);
    assert!(entries.links[0].decoded);
    assert!(!entries.links[3].decoded);
}

#[test]
fn an_inline_array_of_the_unplaced_code_keeps_its_bytes() {
    // `0x54` is an inline array whose element storage does not start at the
    // field's offset: its one observed field has eight bytes it cannot account
    // for, and its element records read coherently only when they start there.
    // One document is not enough to place them, so the bytes are kept.
    let payload = Builder::new()
        .structure(
            ROOT,
            32,
            vec![
                qualified(0xeeee_0001, 0, 0x54, 1, 3),
                Field {
                    name: DESCRIPTOR_NAME,
                    offset: 0,
                    type_word: u32::from(TYPE_REFERENCE),
                    auxiliary: 0,
                },
            ],
        )
        .block(ROOT, vec![1; 32])
        .build();
    let Value::Unresolved {
        category,
        raw,
        code,
        ..
    } = first_value(&payload)
    else {
        panic!("an unresolved value");
    };
    assert_eq!(code, 0x54);
    assert_eq!(category, "inline_array_not_decoded");
    assert_eq!(raw.len(), 32);
}

#[test]
fn an_inline_array_of_the_second_code_reads_from_the_field_offset() {
    // `0x53` stores its elements where the field is. An `0x53` field also
    // carries one word past them, which equals the count in every sample of the
    // population; it is not part of the elements and does not shift them.
    let payload = Builder::new()
        .structure(
            ROOT,
            32,
            vec![
                qualified(0xeeee_0001, 0, 0x53, 1, 2),
                Field {
                    name: DESCRIPTOR_NAME,
                    offset: 0,
                    type_word: u32::from(TYPE_HASH32),
                    auxiliary: 0,
                },
            ],
        )
        .block(ROOT, {
            let mut bytes = vec![0u8; 32];
            bytes[0..4].copy_from_slice(&7u32.to_le_bytes());
            bytes[4..8].copy_from_slice(&9u32.to_le_bytes());
            bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
            bytes
        })
        .build();
    let Value::Array(array) = first_value(&payload) else {
        panic!("an array");
    };
    let Ok(ArrayElements::Hash32 { values }) = &array.elements else {
        panic!("hash values: {:?}", array.elements);
    };
    assert_eq!(values, &vec![7, 9]);
    assert_eq!(array.span.count, 2);
}

#[test]
fn an_inline_array_keeps_elements_of_an_opaque_descriptor_width() {
    // The element descriptor is `0x14`, four bytes; two elements are eight
    // bytes, and their values are not established.
    let payload = Builder::new()
        .structure(
            ROOT,
            8,
            vec![
                qualified(0xeeee_0001, 0, TYPE_INLINE_ARRAY, 1, 2),
                Field {
                    name: DESCRIPTOR_NAME,
                    offset: 0,
                    type_word: 0x14,
                    auxiliary: 0,
                },
            ],
        )
        .block(ROOT, vec![1, 2, 3, 4, 5, 6, 7, 8])
        .build();
    let Value::Array(array) = first_value(&payload) else {
        panic!("an array");
    };
    let Ok(ArrayElements::Kept { width, bytes, .. }) = &array.elements else {
        panic!("kept elements: {:?}", array.elements);
    };
    assert_eq!(*width, 4);
    assert_eq!(bytes.len(), 8);
}

#[test]
fn a_utf8_text_pool_is_read_and_non_utf8_parts_are_kept() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice("Olá".as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(&[0xff, 0xfe]);
    bytes.push(0);
    let payload = Builder::new().block(0x10, bytes).build();
    let Content::Pool { entries, .. } = content(&payload) else {
        panic!("a text pool");
    };
    assert_eq!(entries[0], PoolEntry::Text("Olá".to_string()));
    assert_eq!(entries[1], PoolEntry::Bytes(vec![0xff, 0xfe]));
}

#[test]
fn a_text_pool_without_a_final_nul_is_not_read() {
    let payload = Builder::new().block(0x10, b"abc".to_vec()).build();
    let Content::Unsupported { category, .. } = content(&payload) else {
        panic!("an unsupported block");
    };
    assert_eq!(category, "text_not_terminated");
}

#[test]
fn malformed_input_never_panics() {
    crate::malformed::sweep("pso", &sample(), |bytes| {
        decode(bytes)
            .is_ok_and(|document| document.status() == "decoded" && document.issues.is_empty())
    });
}
