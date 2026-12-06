//! The JSON and XML views carry the same facts. Tests build the document by
//! hand so no game payload is needed.

use super::*;
use lforge_rage9::psin::pso::{
    ArrayHeader, Bitset, Block, Content, Document, EnumValue, Enumeration, Field, FieldValue,
    Location, MapEntries, MapValue, PoolEntry, Record, RecordLink, Resolution, Scalar, Span,
    SpanLayout, Structure, Target, Value,
};
use lforge_rage9::rpf::names::StringTable;
use lforge_rage9::schema::Catalog;

fn field(name: u32, offset: u32, type_word: u32, auxiliary: u32) -> Field {
    Field {
        name,
        offset,
        type_word,
        auxiliary,
    }
}

fn record(offset: u32, values: Vec<(Field, Value)>) -> Record {
    Record {
        offset,
        structure: 0x1111_1111,
        fields: values
            .into_iter()
            .map(|(field, value)| FieldValue {
                field,
                extent: field.width(),
                value,
            })
            .collect(),
    }
}

fn document() -> Document {
    let structure = Structure {
        name: 0x1111_1111,
        signature: 0x2222_2222,
        flags: 0x300,
        size: 12,
        fields: vec![
            field(0xaaaa_0001, 0, 0x21, 0),
            field(0xaaaa_0002, 4, 0x4a, 0),
            field(0xaaaa_0003, 8, 0x9f, 0x42),
        ],
    };
    let records = vec![
        record(
            64,
            vec![
                (structure.fields[0], Value::Scalar(Scalar::F32(1.5))),
                (
                    structure.fields[1],
                    Value::Scalar(Scalar::Hash32(0xdead_beef)),
                ),
                (
                    structure.fields[2],
                    Value::Unresolved {
                        code: 0x9f,
                        upper: 0,
                        auxiliary: 0x42,
                        category: "no_established_width",
                        raw: vec![0x78, 0x56],
                    },
                ),
            ],
        ),
        record(
            76,
            vec![
                (structure.fields[0], Value::Scalar(Scalar::F32(-2.0))),
                (
                    structure.fields[1],
                    Value::Scalar(Scalar::Hash32(0x1234_5678)),
                ),
                (
                    structure.fields[2],
                    Value::Unresolved {
                        code: 0x9f,
                        upper: 0,
                        auxiliary: 0x42,
                        category: "no_established_width",
                        raw: Vec::new(),
                    },
                ),
            ],
        ),
    ];
    Document {
        structures: vec![structure],
        enums: vec![Enumeration {
            name: 0x7777_7777,
            signature: 0,
            values: vec![EnumValue {
                value: 7,
                name: 0x0100,
            }],
        }],
        blocks: vec![
            Block {
                index: 1,
                id: 0x1111_1111,
                offset: 64,
                len: 24,
                content: Content::Records {
                    structure: 0x1111_1111,
                    stride: 12,
                    total: 2,
                    records,
                },
            },
            Block {
                index: 2,
                id: 0x4a,
                offset: 96,
                len: 8,
                content: Content::Pool {
                    kind: lforge_rage9::psin::pso::PoolKind::Hash32,
                    total: 2,
                    entries: vec![
                        PoolEntry::Hash32(0xaaaa_aaaa),
                        PoolEntry::Hash32(0xbbbb_bbbb),
                    ],
                },
            },
        ],
        header: Some(lforge_rage9::psin::pso::Header {
            object_type: 0x7a,
            roots: 1,
            structures: 1,
            enums: 1,
            blocks: 2,
        }),
        truncated: false,
        issues: Vec::new(),
    }
}

#[test]
fn the_counts_match_the_document() {
    let counts = counts(&document());
    assert_eq!(counts.structures, 1);
    assert_eq!(counts.fields, 3);
    assert_eq!(counts.enums, 1);
    assert_eq!(counts.enum_values, 1);
    assert_eq!(counts.blocks, 2);
    assert_eq!(counts.records, 2);
    assert_eq!(counts.records_decoded, 2);
    assert_eq!(counts.structure_blocks, 1);
    assert_eq!(counts.pool_blocks, 1);
    assert_eq!(counts.unsupported_blocks, 0);
    assert_eq!(counts.header_matches, Some(true));
}

/// A document holding one pool whose element values are not read and one array
/// whose elements could not be read: the two ways a value is reached and not
/// read. The bytes are kept and the counts say what was not read.
fn gap_document() -> Document {
    let structure = Structure {
        name: 0x1111_1111,
        signature: 0,
        flags: 0x300,
        size: 4,
        fields: vec![field(0xaaaa_0001, 0, 0x5c, 0)],
    };
    let span = lforge_rage9::psin::pso::Span {
        word: 0,
        resolution: lforge_rage9::psin::pso::Resolution::Null,
        count: 3,
        capacity: 0,
        tail: 0,
        leading: None,
        layout: lforge_rage9::psin::pso::SpanLayout::LengthFirst,
    };
    let records = vec![record(
        64,
        vec![(
            structure.fields[0],
            Value::Array(lforge_rage9::psin::pso::ArrayValue {
                span,
                descriptor: 0,
                elements: Err(lforge_rage9::psin::pso::ContainerFault::new(
                    lforge_rage9::psin::pso::ContainerFaultKind::ElementTypeUndecoded,
                    "the element descriptor's type 0x54f is not decoded",
                )),
            }),
        )],
    )];
    Document {
        structures: vec![structure],
        enums: Vec::new(),
        blocks: vec![
            Block {
                index: 1,
                id: 0x1111_1111,
                offset: 64,
                len: 4,
                content: Content::Records {
                    structure: 0x1111_1111,
                    stride: 4,
                    total: 1,
                    records,
                },
            },
            Block {
                index: 2,
                id: 0x52,
                offset: 68,
                len: 16,
                content: Content::Words {
                    code: 0x52,
                    width: 16,
                    total: 1,
                    bytes: vec![0; 16],
                },
            },
        ],
        header: None,
        truncated: false,
        issues: Vec::new(),
    }
}

#[test]
fn a_value_that_was_reached_and_not_read_is_counted_in_both_views() {
    let document = gap_document();
    let counts = counts(&document);
    assert_eq!(counts.opaque_pools, 1);
    assert_eq!(counts.undecoded_containers, 1);
    assert_eq!(counts.unresolved_references, 0);

    let summary = counts_json(&document);
    let view = document_json(&document, &Catalog::new(), 0);
    for key in [
        "opaquePools",
        "undecodedContainers",
        "unresolvedReferences",
        "truncatedPools",
    ] {
        assert!(summary.get(key).is_some(), "the summary states {key}");
        assert_eq!(
            summary.get(key),
            view["counts"].get(key),
            "the document and the summary state the same {key}"
        );
    }
    assert_eq!(view["counts"]["opaquePools"], 1);
    assert_eq!(view["counts"]["undecodedContainers"], 1);
}

#[test]
fn the_xml_view_states_the_unread_counts_too() {
    let xml = document_xml(&gap_document(), &Catalog::new(), 0, &[]);
    let parsed = roxmltree::Document::parse(&xml).expect("well-formed XML");
    let meta = parsed.root_element();
    assert_eq!(meta.attribute("opaquePools"), Some("1"));
    assert_eq!(meta.attribute("undecodedContainers"), Some("1"));
    assert_eq!(meta.attribute("truncatedPools"), Some("0"));
}

#[test]
fn the_json_view_carries_every_decoded_fact() {
    let names = Catalog::new();
    let value = document_json(&document(), &names, usize::MAX);
    assert_eq!(value["status"], "decoded");
    assert_eq!(value["counts"]["records"], 2);
    assert_eq!(value["structures"][0]["name"], "0x11111111");
    assert_eq!(value["structures"][0]["fields"][1]["typeName"], "hash32");
    assert_eq!(value["enums"][0]["values"][0]["value"], 7);
    let records = value["blocks"][0]["records"].as_array().expect("records");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["fields"][0]["value"]["value"], 1.5);
    assert_eq!(records[0]["fields"][1]["value"]["value"], "0xDEADBEEF");
    assert_eq!(records[0]["fields"][2]["value"]["kind"], "unresolved");
    assert_eq!(records[0]["fields"][2]["value"]["bytes"], "7856");
    assert_eq!(value["blocks"][1]["entries"][0]["value"], "0xAAAAAAAA");
}

#[test]
fn a_sampled_json_view_keeps_the_counts_but_not_the_records() {
    let names = Catalog::new();
    let value = document_json(&document(), &names, 0);
    assert_eq!(value["counts"]["records"], 2);
    assert_eq!(value["blocks"][0]["decoded"], 2);
    assert!(value["blocks"][0].get("records").is_none());
    assert!(value["blocks"][1].get("entries").is_none());

    // One block of detail: the first block only.
    let value = document_json(&document(), &names, 1);
    assert!(value["blocks"][0].get("records").is_some());
    assert!(value["blocks"][1].get("entries").is_none());
}

#[test]
fn the_xml_view_is_well_formed_and_carries_the_same_facts() {
    let source = [
        ("archive", "example.rpf".to_string()),
        ("row", "7".to_string()),
    ];
    let text = document_xml(&document(), &Catalog::new(), usize::MAX, &source);
    let parsed = roxmltree::Document::parse(&text).expect("the XML parses");
    let root = parsed.root_element();
    assert_eq!(root.tag_name().name(), "meta");
    assert_eq!(root.attribute("status"), Some("decoded"));
    // A version-aware reader can tell the contract from the document itself.
    assert_eq!(
        root.attribute("schema"),
        Some("leonida-forge.psin-document/4")
    );
    assert_eq!(root.attribute("records"), Some("2"));
    let source_element = root
        .children()
        .find(|node| node.has_tag_name("source"))
        .expect("the source element");
    assert_eq!(source_element.attribute("archive"), Some("example.rpf"));
    assert_eq!(source_element.attribute("row"), Some("7"));

    let structure = root
        .children()
        .find(|node| node.has_tag_name("structure"))
        .expect("the structure element");
    assert_eq!(structure.attribute("name"), Some("0x11111111"));
    assert_eq!(structure.attribute("size"), Some("12"));
    let fields: Vec<_> = structure
        .children()
        .filter(|node| node.has_tag_name("field"))
        .collect();
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[1].attribute("typeName"), Some("hash32"));
    assert_eq!(fields[2].attribute("extent"), Some("4"));

    let blocks: Vec<_> = root
        .children()
        .filter(|node| node.has_tag_name("block"))
        .collect();
    assert_eq!(blocks.len(), 2);
    let records: Vec<_> = blocks[0]
        .children()
        .filter(|node| node.has_tag_name("record"))
        .collect();
    assert_eq!(records.len(), 2);
    let values: Vec<_> = records[0]
        .descendants()
        .filter(|node| node.has_tag_name("value"))
        .collect();
    assert_eq!(values[0].attribute("kind"), Some("scalar"));
    assert_eq!(values[0].attribute("text"), Some("1.5"));
    assert_eq!(values[1].attribute("hash"), Some("0xDEADBEEF"));
    assert_eq!(values[2].attribute("kind"), Some("unresolved"));
    assert_eq!(values[2].attribute("bytes"), Some("7856"));

    let members: Vec<_> = root
        .children()
        .filter(|node| node.has_tag_name("enum"))
        .flat_map(|node| node.children().filter(|child| child.has_tag_name("member")))
        .collect();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].attribute("value"), Some("7"));
}

#[test]
fn an_unsupported_block_is_named_in_both_views() {
    let mut document = document();
    document.blocks[0].content = Content::unsupported("not_whole_records", "no structure");
    let value = document_json(&document, &Catalog::new(), usize::MAX);
    assert_eq!(value["blocks"][0]["kind"], "unsupported");
    assert_eq!(value["blocks"][0]["reason"], "no structure");
    assert_eq!(value["status"], "partial");
    let text = document_xml(&document, &Catalog::new(), usize::MAX, &[]);
    let parsed = roxmltree::Document::parse(&text).expect("the XML parses");
    let block = parsed
        .root_element()
        .children()
        .find(|node| node.has_tag_name("block"))
        .expect("the block element");
    assert_eq!(block.attribute("kind"), Some("unsupported"));
    assert_eq!(block.attribute("reason"), Some("no structure"));
}

#[test]
fn a_resolved_name_is_an_attribute_beside_the_hash() {
    let mut table = StringTable::default();
    table.add(lforge_rage9::rpf::names::TableEntry {
        name: "fRainbow".into(),
        uses: lforge_rage9::rpf::names::Use::IDENTIFIER,
        declared: None,
        context: None,
    });
    let names = Catalog::from_table(&table);
    let hash = lforge_rage9::schema::identifier_hash(b"fRainbow");
    let mut document = document();
    document.structures[0].fields[0].name = hash;
    let value = document_json(&document, &names, usize::MAX);
    assert_eq!(
        value["structures"][0]["fields"][0]["name"],
        format!("0x{hash:08X}")
    );
    assert_eq!(
        value["structures"][0]["fields"][0]["nameCandidates"]["name"],
        "fRainbow"
    );
}

#[test]
fn a_character_xml_cannot_carry_is_spelled_out() {
    let escaped = escape("bell\u{7}tab\ttail");
    assert_eq!(escaped, "bell\\u{7}tab\ttail");
    assert!(!escaped.chars().any(|character| character == '\u{7}'));
}

#[test]
fn a_number_json_cannot_carry_keeps_its_reading() {
    use lforge_rage9::psin::pso::Scalar;

    let names = Catalog::new();
    let nan = scalar_json(&Scalar::F32(f32::NAN), &names);
    assert!(nan["value"].is_null());
    assert_eq!(nan["valueText"], "NaN");
    let infinite = scalar_json(&Scalar::F32(f32::NEG_INFINITY), &names);
    assert_eq!(infinite["valueText"], "-Infinity");
    let finite = scalar_json(&Scalar::F32(1.5), &names);
    assert_eq!(finite["value"], 1.5);
    assert!(finite.get("valueText").is_none());
}

#[test]
fn a_unique_candidate_is_a_candidate_and_not_a_verified_identity() {
    let mut names = Catalog::new();
    names.insert("fRainbow", lforge_rage9::schema::Source::Dictionary);
    let hash = lforge_rage9::schema::identifier_hash(b"fRainbow");
    let candidates = named(&names, hash);
    assert_eq!(candidates["status"], "unique");
    assert_eq!(candidates["name"], "fRainbow");
    assert_eq!(
        named(&names, 0x1234_5678),
        json!({ "status": "unresolved" })
    );
}

#[test]
fn every_candidate_of_an_ambiguous_hash_is_written() {
    // A constructed collision: `aqaa` and `elue` are the same 32-bit hash, so
    // the document must present both and call neither the answer.
    let mut names = Catalog::new();
    names.insert("aqaa", lforge_rage9::schema::Source::Dictionary);
    names.insert("elue", lforge_rage9::schema::Source::Executable);
    let candidates = named(&names, 0x18be_d31f);
    assert_eq!(candidates["status"], "ambiguous");
    assert_eq!(candidates["names"].as_array().map(Vec::len), Some(2));
    assert_eq!(candidates["candidates"].as_array().map(Vec::len), Some(2));
    assert!(candidates.get("name").is_none());
}

#[test]
fn a_verified_identity_states_its_basis() {
    let mut names = Catalog::new();
    assert!(names.insert_adjudicated(
        0x0c92_8991,
        "Position",
        "the field order matches the documented previous generation"
    ));
    let candidates = named(&names, 0x0c92_8991);
    assert_eq!(candidates["status"], "unique");
    assert_eq!(candidates["name"], "Position");
    assert!(candidates.get("basis").is_none());
}

#[test]
fn the_xml_names_a_hash_beside_it_and_keeps_the_hash_as_the_name() {
    let mut names = Catalog::new();
    let hash = lforge_rage9::schema::identifier_hash(b"fRainbow");
    names.insert("fRainbow", lforge_rage9::schema::Source::Dictionary);
    let mut document = document();
    document.structures[0].fields[0].name = hash;
    let text = document_xml(&document, &names, usize::MAX, &[]);
    let parsed = roxmltree::Document::parse(&text).expect("well-formed XML");
    let field = parsed
        .descendants()
        .find(|node| node.has_tag_name("field"))
        .expect("a field element");
    assert_eq!(
        field.attribute("name"),
        Some(format!("0x{hash:08X}").as_str())
    );
    assert_eq!(field.attribute("nameStatus"), Some("unique"));
    assert_eq!(field.attribute("resolvedName"), Some("fRainbow"));
}

/// A document whose blocks are the two pool shapes the container stores.
fn pool_document() -> Document {
    let mut document = document();
    document.blocks.push(Block {
        index: 3,
        id: 0x31,
        offset: 128,
        len: 32,
        content: Content::Words {
            code: 0x31,
            width: 16,
            total: 2,
            bytes: vec![0xAB; 32],
        },
    });
    document.blocks.push(Block {
        index: 4,
        id: 0x5C,
        offset: 160,
        len: 16,
        content: Content::ArrayHeaders {
            code: 0x5C,
            total: 1,
            headers: vec![ArrayHeader {
                count: 3,
                capacity: 3,
                reference: (5u64 << 20) | 2,
            }],
        },
    });
    document
}

#[test]
fn the_pool_shapes_are_reported_with_their_bounds() {
    let value = document_json(&pool_document(), &Catalog::new(), usize::MAX);
    let words = &value["blocks"][2];
    assert_eq!(words["kind"], "elements");
    assert_eq!(words["elementType"], "0x0031");
    assert_eq!(words["width"], 16);
    assert_eq!(words["total"], 2);
    assert_eq!(words["decoded"], 2);
    assert_eq!(words["valueKind"], "not established");
    let headers = &value["blocks"][3];
    assert_eq!(headers["kind"], "array_headers");
    assert_eq!(headers["elementType"], "0x005C");
    assert_eq!(headers["headers"][0]["count"], 3);
    assert_eq!(headers["headers"][0]["block"], 2);
    assert_eq!(headers["headers"][0]["offset"], 5);
    // The blocks are counted where the counts state them.
    assert_eq!(value["counts"]["blocks"], 4);
}

#[test]
fn a_pool_block_keeps_its_own_type_apart_from_its_element_type() {
    // A block element already carries its own `type`; a second attribute of
    // that name would make the document invalid XML.
    let source = [("archive", "example.rpf".to_string())];
    let text = document_xml(&pool_document(), &Catalog::new(), usize::MAX, &source);
    let parsed = roxmltree::Document::parse(&text).expect("the XML parses");
    let blocks: Vec<roxmltree::Node> = parsed
        .descendants()
        .filter(|node| node.has_tag_name("block"))
        .collect();
    assert_eq!(blocks.len(), 4);
    for block in &blocks {
        let names: Vec<&str> = block
            .attributes()
            .map(|attribute| attribute.name())
            .collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "a repeated attribute: {names:?}");
    }
    assert_eq!(blocks[2].attribute("type"), Some("0x00000031"));
    assert_eq!(blocks[2].attribute("elementType"), Some("0x0031"));
    assert_eq!(blocks[3].attribute("kind"), Some("array_headers"));
    let header = blocks[3]
        .children()
        .find(|node| node.has_tag_name("header"))
        .expect("the header element");
    assert_eq!(header.attribute("count"), Some("3"));
}

#[test]
fn a_map_with_entries_renders_well_formed_xml() {
    // The entries are links, and an element that carries attributes and no
    // children has to close itself: a `</entry>` after bare attributes is not
    // XML.
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a records block");
    };
    let link = |index: u32| lforge_rage9::psin::pso::RecordLink {
        index,
        target: lforge_rage9::psin::pso::Target {
            block: 2,
            record: index,
            offset: index * 8,
            structure: 0x2222_2222,
        },
        decoded: true,
    };
    records[0].fields[0].value = Value::Map(Box::new(lforge_rage9::psin::pso::MapValue {
        span: lforge_rage9::psin::pso::Span {
            word: 6,
            resolution: lforge_rage9::psin::pso::Resolution::Located(
                lforge_rage9::psin::pso::Location {
                    block: 2,
                    offset: 0,
                    len: 16,
                },
            ),
            count: 2,
            capacity: 2,
            tail: 0,
            leading: None,
            layout: lforge_rage9::psin::pso::SpanLayout::MapLeading,
        },
        key_descriptor: 0,
        value_descriptor: 1,
        entries: Ok(lforge_rage9::psin::pso::MapEntries {
            structure: 0x2222_2222,
            stride: 8,
            links: vec![link(0), link(1)],
            available: 2,
            unavailable: 0,
        }),
    }));
    let xml = document_xml(&document, &Catalog::new(), usize::MAX, &[]);
    let parsed = roxmltree::Document::parse(&xml).expect("well-formed XML");
    let entries: Vec<_> = parsed
        .descendants()
        .filter(|node| node.has_tag_name("entry") && node.attribute("record").is_some())
        .collect();
    assert_eq!(entries.len(), 2, "{xml}");
    assert_eq!(entries[0].attribute("record"), Some("0"));
    assert_eq!(entries[1].attribute("offset"), Some("8"));
    let value = parsed
        .descendants()
        .find(|node| node.attribute("kind") == Some("map"))
        .expect("the map value");
    assert_eq!(value.attribute("stride"), Some("8"));
}

#[test]
fn an_opaque_value_is_reported_apart_from_an_unresolved_one() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a records block");
    };
    records[0].fields[2].value = Value::Opaque {
        code: 0x0e4d,
        upper: 0,
        auxiliary: 0,
        width: 4,
        raw: vec![1, 2, 3, 4],
    };
    let json = document_json(&document, &Catalog::new(), usize::MAX);
    let value = &json["blocks"][0]["records"][0]["fields"][2]["value"];
    assert_eq!(value["kind"], "opaque");
    assert_eq!(value["type"], "0x0E4D");
    assert_eq!(value["width"], 4);
    assert_eq!(value["bytes"], "01020304");
    let xml = document_xml(&document, &Catalog::new(), usize::MAX, &[]);
    let parsed = roxmltree::Document::parse(&xml).expect("well-formed XML");
    let node = parsed
        .descendants()
        .find(|node| node.attribute("kind") == Some("opaque"))
        .expect("an opaque node");
    assert_eq!(node.attribute("width"), Some("4"));
    assert_eq!(node.attribute("bytes"), Some("01020304"));
    assert_eq!(counts(&document).opaque_fields, 1);
}

#[test]
fn a_wide_bitset_serializes_every_byte() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a records block");
    };
    records[0].fields[2].value = Value::Bitset(Bitset {
        bytes: vec![1; 28],
        bit_count: Some(205),
        width: 28,
        lane: 4,
        enumeration: 0x7777_7777,
    });
    let json = document_json(&document, &Catalog::new(), usize::MAX);
    let value = &json["blocks"][0]["records"][0]["fields"][2]["value"];
    assert_eq!(value["kind"], "bitset");
    assert_eq!(value["bitsWide"], true);
    assert_eq!(value["width"], 28);
    assert_eq!(value["lane"], 4);
    assert_eq!(value["bitCount"], 205);
    assert_eq!(value["bytes"].as_str().expect("hex").len(), 56);
    // The 64-bit word is named as the low half it is, so no reader takes it for
    // the whole value.
    assert!(value.get("bits").is_none());
    assert_eq!(value["bitsLow64"], "0x0101010101010101");
    assert!(
        value["note"]
            .as_str()
            .expect("note")
            .contains("low 64 bits")
    );
    let xml = document_xml(&document, &Catalog::new(), usize::MAX, &[]);
    let parsed = roxmltree::Document::parse(&xml).expect("well-formed XML");
    let node = parsed
        .descendants()
        .find(|node| node.attribute("kind") == Some("bitset"))
        .expect("a bit set node");
    assert_eq!(node.attribute("width"), Some("28"));
    assert_eq!(node.attribute("bitsWide"), Some("true"));
    assert_eq!(node.attribute("bitsLow64"), Some("0x0101010101010101"));
    assert_eq!(node.attribute("bits"), None);
    assert_eq!(counts(&document).bitsets_wide, 1);
}

#[test]
fn an_unavailable_map_entry_is_reported_in_both_views() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a records block");
    };
    let link = |index: u32, decoded: bool| RecordLink {
        index,
        target: Target {
            block: 2,
            record: index,
            offset: index * 8,
            structure: 0x2222_2222,
        },
        decoded,
    };
    records[0].fields[0].value = Value::Map(Box::new(MapValue {
        span: Span {
            word: 6,
            resolution: Resolution::Located(Location {
                block: 2,
                offset: 0,
                len: 16,
            }),
            count: 2,
            capacity: 2,
            tail: 0,
            leading: None,
            layout: SpanLayout::MapLeading,
        },
        key_descriptor: 0,
        value_descriptor: 1,
        entries: Ok(MapEntries {
            structure: 0x2222_2222,
            stride: 8,
            links: vec![link(0, true), link(1, false)],
            available: 1,
            unavailable: 1,
        }),
    }));
    let json = document_json(&document, &Catalog::new(), usize::MAX);
    let entries = &json["blocks"][0]["records"][0]["fields"][0]["value"]["entries"];
    assert_eq!(entries["available"], 1);
    assert_eq!(entries["unavailable"], 1);
    assert_eq!(entries["links"][1]["decoded"], false);
    let xml = document_xml(&document, &Catalog::new(), usize::MAX, &[]);
    let parsed = roxmltree::Document::parse(&xml).expect("well-formed XML");
    let entries: Vec<_> = parsed
        .descendants()
        .filter(|node| node.has_tag_name("entry"))
        .collect();
    assert_eq!(entries[1].attribute("decoded"), Some("false"));
    assert_eq!(counts(&document).map_entries_unavailable, 1);
}
