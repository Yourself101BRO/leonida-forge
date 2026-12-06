//! Row building from a decoded container. No window is needed.

use lforge_rage9::schema::Catalog;

use super::*;

fn names(lines: &str) -> Catalog {
    use lforge_rage9::rpf::names::Use;
    use lforge_rage9::rpf::names::table::TableEntry;

    // A metadata name is an identifier, not a file name. The catalog keeps
    // exactly those records for this context.
    let mut table = lforge_rage9::rpf::names::StringTable::default();
    for line in lines.lines().map(str::trim).filter(|line| !line.is_empty()) {
        table.add(TableEntry {
            name: line.to_string().into(),
            uses: Use::IDENTIFIER,
            declared: None,
            context: None,
        });
    }
    Catalog::from_table(&table)
}

fn document() -> Document {
    Document {
        structures: vec![lforge_rage9::psin::pso::Structure {
            name: 0x1111_1111,
            signature: 0x2222_2222,
            flags: 0x300,
            size: 8,
            fields: vec![
                Field {
                    name: 0xaaaa_0001,
                    offset: 0,
                    type_word: 0x21u32,
                    auxiliary: 0,
                },
                Field {
                    name: 0xaaaa_0002,
                    offset: 4,
                    type_word: 0x4au32,
                    auxiliary: 0,
                },
            ],
        }],
        enums: Vec::new(),
        blocks: vec![Block {
            index: 1,
            id: 0x1111_1111,
            offset: 64,
            len: 8,
            content: Content::Records {
                structure: 0x1111_1111,
                stride: 8,
                total: 1,
                records: vec![Record {
                    offset: 64,
                    structure: 0x1111_1111,
                    fields: vec![
                        FieldValue {
                            field: Field {
                                name: 0xaaaa_0001,
                                offset: 0,
                                type_word: 0x21u32,
                                auxiliary: 0,
                            },
                            extent: Some(4),
                            value: Value::Scalar(Scalar::F32(1.5)),
                        },
                        FieldValue {
                            field: Field {
                                name: 0xaaaa_0002,
                                offset: 4,
                                type_word: 0x4au32,
                                auxiliary: 0,
                            },
                            extent: Some(4),
                            value: Value::Scalar(Scalar::Hash32(0xdead_beef)),
                        },
                    ],
                }],
            },
        }],
        header: Some(lforge_rage9::psin::pso::Header {
            object_type: 0x7a,
            roots: 1,
            structures: 1,
            enums: 0,
            blocks: 1,
        }),
        truncated: false,
        issues: Vec::new(),
    }
}

#[test]
fn the_rows_are_a_pre_order_walk() {
    let tree = build(&document(), &Catalog::new());
    let labels: Vec<&str> = tree.rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(labels[0], "schema");
    assert!(labels[1].starts_with("structure 0x11111111"));
    assert!(labels[2].starts_with("0xAAAA0001"));
    assert!(labels[3].starts_with("0xAAAA0002"));
    assert_eq!(labels[4], "instances");
    assert!(labels[5].starts_with("block 1"));
    assert!(labels[6].starts_with("record 64"));
    assert_eq!(tree.status, "decoded");
    assert!(!tree.has_more);
    assert_eq!(tree.loaded, tree.rows.len());
    let depths: Vec<usize> = tree.rows.iter().map(|row| row.depth).collect();
    assert_eq!(depths, [0, 1, 2, 2, 0, 1, 2, 3, 3]);
}

/// Collects the labels a viewer shows by walking every page from the start.
///
/// The viewer reaches rows past the first page with these same calls, so the
/// collected labels are exactly what a reader can reach.
fn page_walk(mut page: impl FnMut(usize) -> Tree) -> Vec<String> {
    let mut labels = Vec::new();
    let mut start = 0;
    for _ in 0..64 {
        let tree = page(start);
        assert_eq!(tree.loaded, start + tree.rows.len());
        labels.extend(tree.rows.iter().map(|row| row.label.clone()));
        if !tree.has_more {
            return labels;
        }
        assert!(
            !tree.rows.is_empty(),
            "a page with more rows makes progress"
        );
        start = tree.loaded;
    }
    panic!("the walk never ended: {} rows in", labels.len());
}

#[test]
fn a_row_past_the_first_page_is_reachable() {
    let document = document();
    let whole: Vec<String> = build_page_with(&document, &Catalog::new(), 0, usize::MAX)
        .rows
        .iter()
        .map(|row| row.label.clone())
        .collect();
    let paged = page_walk(|skip| build_page_with(&document, &Catalog::new(), skip, 4));
    assert!(whole.len() > 4, "the document spans more than one page");
    assert_eq!(paged, whole);
}

/// The `document()` fixture with `count` records, each at its own offset.
fn many_records(count: u32) -> Document {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("the fixture holds records");
    };
    let template = records[0].clone();
    records.clear();
    for index in 0..count {
        let mut record = template.clone();
        record.offset = template.offset + index * 8;
        records.push(record);
    }
    document
}

/// Walks every filtered page of `kept` and returns the labels shown.
fn filtered_walk(
    document: &lforge_core::metadata::Document,
    names: &Catalog,
    kept: &Kept,
    page: usize,
) -> Vec<String> {
    let mut labels = Vec::new();
    let mut skip = 0;
    loop {
        let tree = filtered_page(document, names, kept, skip, page);
        assert_eq!(tree.loaded, skip + tree.rows.len());
        labels.extend(tree.rows.iter().map(|row| row.label.clone()));
        if !tree.has_more {
            return labels;
        }
        assert!(!tree.rows.is_empty(), "a filtered page makes progress");
        skip = tree.loaded;
    }
}

#[test]
fn a_match_past_the_first_page_is_found_with_the_rows_that_hold_it() {
    let document = many_records(12_000);
    let whole = lforge_core::metadata::Document::Pso(document.clone());
    let names = Catalog::new();
    // The last record's row, which no first page holds.
    let needle = format!("record {}", 64 + 11_999 * 8);
    let first = build_page(&document, &names, 0);
    assert!(
        first.rows.iter().all(|row| row.label.as_str() != needle),
        "the fixture must put the match past the first page"
    );
    let kept = scan(
        &whole,
        &names,
        &needle,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a finished scan");
    assert!(
        kept.count() > 1,
        "the match and the rows that hold it are kept, not only the match"
    );
    assert!(
        kept.scanned() > PAGE_ROWS,
        "the scan covered the whole document"
    );
    let labels = filtered_walk(&whole, &names, &kept, 64);
    assert!(
        labels.iter().any(|label| label.starts_with(&needle)),
        "the match is reachable: {} rows shown",
        labels.len()
    );
    // Paging the kept rows loses and repeats nothing.
    let every: Vec<String> = filtered_page(&whole, &names, &kept, 0, usize::MAX)
        .rows
        .iter()
        .map(|row| row.label.clone())
        .collect();
    assert_eq!(labels, every);
}

#[test]
fn a_child_past_the_former_child_limit_is_found_with_its_record() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("the fixture holds records");
    };
    let template = records[0].fields[0].clone();
    records[0].fields = (0..600u32)
        .map(|index| {
            let mut field = template.clone();
            field.field.name = 0xbbbb_0000 + index;
            field.value = Value::Scalar(Scalar::Hash32(0xbbbb_0000 + index));
            field
        })
        .collect();
    let names = Catalog::new();
    let needle = format!("0x{:08X}", 0xbbbb_0000u32 + 599);
    let whole = lforge_core::metadata::Document::Pso(document);
    let kept = scan(
        &whole,
        &names,
        &needle,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a finished scan");
    let labels = filtered_walk(&whole, &names, &kept, 32);
    let at = labels
        .iter()
        .position(|label| label.starts_with(&needle))
        .unwrap_or_else(|| panic!("the 600th field is kept: {labels:?}"));
    assert!(
        labels[..at]
            .iter()
            .any(|label| label.starts_with("record ")),
        "the record that holds the field is kept above it"
    );
}

#[test]
fn a_cancelled_scan_reports_nothing() {
    let cancel = std::sync::atomic::AtomicBool::new(true);
    let whole = lforge_core::metadata::Document::Pso(document());
    assert!(
        scan(&whole, &Catalog::new(), "record", &cancel).is_none(),
        "a cancelled scan must not be reported as a finished one"
    );
}

#[test]
fn a_document_longer_than_one_page_is_walked_page_by_page() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("the fixture holds records");
    };
    let template = records[0].clone();
    records.clear();
    for index in 0..12_000u32 {
        let mut record = template.clone();
        record.offset = template.offset + index * 8;
        records.push(record);
    }
    // One unbounded page is every row the document holds; the walk must match
    // it, so no row is lost or repeated at a page boundary.
    let whole: Vec<String> = build_page_with(&document, &Catalog::new(), 0, usize::MAX)
        .rows
        .iter()
        .map(|row| row.label.clone())
        .collect();
    assert!(
        whole.len() > PAGE_ROWS,
        "the fixture must need a second page: {} rows",
        whole.len()
    );
    let first = build_page(&document, &Catalog::new(), 0);
    assert_eq!(first.rows.len(), PAGE_ROWS);
    assert!(first.has_more);
    assert_eq!(first.loaded, PAGE_ROWS);
    assert_eq!(
        page_walk(|skip| build_page(&document, &Catalog::new(), skip)),
        whole
    );
}

#[test]
fn collapsing_a_group_hides_the_rows_under_it() {
    let tree = build(&document(), &Catalog::new());
    let mut collapsed = HashSet::new();
    let all = tree.visible(&collapsed, "");
    assert_eq!(all.len(), tree.rows.len());
    collapsed.insert(0);
    let shown = tree.visible(&collapsed, "");
    assert_eq!(shown, vec![0, 4, 5, 6, 7, 8]);
    assert_eq!(tree.descendants(0), 3);
}

#[test]
fn a_collapsed_record_hides_its_fields() {
    let tree = build(&document(), &Catalog::new());
    let mut collapsed = HashSet::new();
    collapsed.insert(6);
    let shown = tree.visible(&collapsed, "");
    assert_eq!(shown, vec![0, 1, 2, 3, 4, 5, 6]);
    assert_eq!(tree.descendants(6), 2);
}

/// The filter the one-pass implementation replaced: a lowercased containment
/// test and a backwards walk to each match's ancestors. The rewrite must
/// return exactly these rows.
fn visible_by_scan(tree: &Tree, filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    if needle.is_empty() {
        return tree.visible(&HashSet::new(), filter);
    }
    let mut keep: HashSet<usize> = HashSet::new();
    for (index, row) in tree.rows.iter().enumerate() {
        if !(row.label.to_lowercase().contains(&needle)
            || row.detail.to_lowercase().contains(&needle))
        {
            continue;
        }
        keep.insert(index);
        let mut depth = row.depth;
        let mut at = index;
        while depth > 0 && at > 0 {
            at -= 1;
            let candidate = &tree.rows[at];
            if candidate.depth < depth {
                depth = candidate.depth;
                keep.insert(at);
            }
        }
    }
    (0..tree.rows.len())
        .filter(|index| keep.contains(index))
        .collect()
}

/// The one-pass filter returns the rows the scan returned, on every form.
#[test]
fn the_one_pass_filter_matches_the_scan_it_replaced() {
    let psin = build(&document(), &Catalog::new());
    let rbf0 = build_rbf0(&rbf0_document());
    let pmap = build_pmap(&pmap_document(), &Catalog::new());
    let odrp = build_odrp(&resource_document(), &Catalog::new());
    for tree in [&psin, &rbf0, &pmap, &odrp] {
        for filter in ["", "0x", "a", "type", "field", "record", "value", "zzz"] {
            assert_eq!(
                tree.visible(&HashSet::new(), filter),
                visible_by_scan(tree, filter),
                "filter {filter:?} over {} rows",
                tree.rows.len()
            );
        }
    }
}

#[test]
fn a_filter_keeps_the_matching_rows_and_their_ancestors() {
    let tree = build(&document(), &Catalog::new());
    let shown = tree.visible(&HashSet::new(), "1.5");
    // The record's value row, and the groups, block and record that hold it.
    assert_eq!(shown, vec![4, 5, 6, 7]);
}

#[test]
fn a_filter_reaches_into_a_collapsed_group() {
    let tree = build(&document(), &Catalog::new());
    let mut collapsed = HashSet::new();
    collapsed.insert(0);
    assert_eq!(tree.visible(&collapsed, "1.5"), vec![4, 5, 6, 7]);
}

#[test]
fn a_filter_matches_case_insensitively() {
    let tree = build(&document(), &Catalog::new());
    assert_eq!(
        tree.visible(&HashSet::new(), "0xdeadbeef").len(),
        tree.visible(&HashSet::new(), "0xDEADBEEF").len()
    );
}

#[test]
fn a_resolved_name_is_shown_beside_the_hash() {
    let hash = lforge_rage9::schema::identifier_hash(b"fRainbow");
    let mut document = document();
    // Name the collection's second field with a hash the table reproduces.
    document.structures[0].fields[1].name = hash;
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a structure block");
    };
    records[0].fields[1].field.name = hash;
    records[0].fields[1].value = Value::Scalar(Scalar::Hash32(hash));
    let tree = build(&document, &names("fRainbow\n"));
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.contains(&format!("0x{hash:08X}")) && row.detail.contains("hash32"))
        .expect("the value row");
    assert!(row.label.contains("fRainbow"), "{}", row.label);
    assert_eq!(row.tone, Tone::Accent);
}

#[test]
fn the_parent_of_a_row_is_the_nearest_shallower_one() {
    let tree = build(&document(), &Catalog::new());
    assert_eq!(tree.parent(2), Some(1));
    assert_eq!(tree.parent(1), Some(0));
    assert_eq!(tree.parent(0), None);
    assert_eq!(tree.parent(7), Some(6));
}

#[test]
fn an_unsupported_block_is_a_warning() {
    let mut document = document();
    document.blocks[0].content = Content::unsupported("not_whole_records", "no structure");
    let tree = build(&document, &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.contains("unsupported"))
        .expect("the block row");
    assert_eq!(row.tone, Tone::Warning);
    assert!(!row.expandable);
}

#[test]
fn an_unresolved_field_keeps_its_bytes_in_the_detail() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a structure block");
    };
    records[0].fields[0].value = Value::Unresolved {
        category: "no_established_width",
        code: 0x9f,
        upper: 0,
        auxiliary: 0,
        raw: vec![0x78, 0x56, 0x34, 0x12],
    };
    let tree = build(&document, &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.detail.contains("no_established_width"))
        .expect("the field row");
    assert!(row.label.starts_with("0xAAAA0001"), "{}", row.label);
    assert!(row.detail.contains("0x009F"), "{}", row.detail);
    assert!(row.detail.contains("78 56 34 12"), "{}", row.detail);
    assert_eq!(row.tone, Tone::Warning);
}

/// A kept array and an empty array are both rows of their own.
///
/// The two outcomes no sample of `data/ai/vehiclelayoutsets` produces: an
/// element with an established stride whose value the decoder does not read
/// keeps its bytes, and a container that states no element at all is read as
/// empty whatever its element type is.
#[test]
fn a_kept_array_and_an_empty_array_are_rows_of_their_own() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a structure block");
    };
    let span = lforge_rage9::psin::pso::Span {
        word: 0x0200_0000_0200,
        resolution: lforge_rage9::psin::pso::Resolution::Located(
            lforge_rage9::psin::pso::Location {
                block: 1,
                offset: 64,
                len: 8,
            },
        ),
        count: 2,
        capacity: 2,
        tail: 0,
        leading: None,
        layout: lforge_rage9::psin::pso::SpanLayout::ReferenceFirst,
    };
    records[0].fields[0].value = Value::Array(lforge_rage9::psin::pso::ArrayValue {
        span,
        descriptor: 0,
        // A `0x4d` pool stores four bytes an element and this decoder reads
        // eight for a `0x4d` field, so the elements are kept at four.
        elements: Ok(ArrayElements::Kept {
            code: 0x4d,
            width: 4,
            bytes: vec![0; 8],
        }),
    });
    records[0].fields[1].value = Value::Array(lforge_rage9::psin::pso::ArrayValue {
        span: lforge_rage9::psin::pso::Span { count: 0, ..span },
        descriptor: 1,
        elements: Ok(ArrayElements::Empty { word: 0x31 }),
    });
    let tree = build(&document, &Catalog::new());
    let kept = tree
        .rows
        .iter()
        .find(|row| row.detail.contains("elements kept"))
        .expect("the kept array row");
    assert!(kept.label.starts_with("0xAAAA0001"), "{}", kept.label);
    assert!(kept.detail.starts_with("array[2]"), "{}", kept.detail);
    assert!(kept.detail.contains("0x004D"), "{}", kept.detail);
    assert!(kept.detail.contains("4 B"), "{}", kept.detail);
    assert!(kept.detail.contains("2 elements kept"), "{}", kept.detail);
    assert!(
        kept.detail.contains("value not established"),
        "{}",
        kept.detail
    );
    assert_eq!(kept.tone, Tone::Warning);
    let empty = tree
        .rows
        .iter()
        .find(|row| row.detail.contains("holds nothing"))
        .expect("the empty array row");
    assert!(empty.detail.starts_with("array[0]"), "{}", empty.detail);
    assert!(empty.detail.contains("0x0031"), "{}", empty.detail);
    assert_eq!(empty.tone, Tone::Muted);
}

/// Times the row build and the filter scan of one large decoded document, so
/// the cost a window pays per keystroke can be measured without a window.
/// Set `LF_TEST_METADATA_BLOB` to a stored payload.
#[test]
#[ignore = "requires LF_TEST_METADATA_BLOB, a stored payload to measure"]
fn profile_large_document_filter() {
    let Ok(path) = std::env::var("LF_TEST_METADATA_BLOB") else {
        return;
    };
    let bytes = std::fs::read(path).expect("the payload");
    let document =
        lforge_core::metadata::decode_with_split(&bytes, None).expect("a decoded document");
    let start = std::time::Instant::now();
    let tree = match &document {
        lforge_core::metadata::Document::Pso(inner) => build(inner, &Catalog::new()),
        lforge_core::metadata::Document::Pmap(inner) => build_pmap(inner, &Catalog::new()),
        lforge_core::metadata::Document::Rbf0(inner) => build_rbf0(inner),
        lforge_core::metadata::Document::Odrp(inner) => build_odrp(inner, &Catalog::new()),
    };
    println!("build: {:?} rows {}", start.elapsed(), tree.rows.len());
    for filter in ["", "type", "type 0x004", "opaque", "zzzznotfound"] {
        let start = std::time::Instant::now();
        let visible = tree.visible(&HashSet::new(), filter);
        println!(
            "filter {filter:?}: {:?} visible {}",
            start.elapsed(),
            visible.len()
        );
        assert_eq!(
            visible,
            visible_by_scan(&tree, filter),
            "filter {filter:?} differs from the scan it replaced"
        );
    }
}

/// A map entry is a link. Copying it must identify its target block and
/// record, not just the structure both entries share.
#[test]
fn a_map_entry_copy_identifies_its_block_and_record() {
    use lforge_rage9::psin::pso::{
        MapEntries, MapValue, RecordLink, Resolution, Span, SpanLayout, Target,
    };
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a structure block");
    };
    records[0].fields[0].value = Value::Map(Box::new(MapValue {
        span: Span {
            word: 0x0100_0000_0100,
            resolution: Resolution::Null,
            count: 1,
            capacity: 1,
            tail: 0,
            leading: Some(1),
            layout: SpanLayout::MapLeading,
        },
        key_descriptor: 0,
        value_descriptor: 1,
        entries: Ok(MapEntries {
            structure: 0x3333_3333,
            stride: 16,
            links: vec![RecordLink {
                index: 0,
                target: Target {
                    block: 2,
                    record: 5,
                    offset: 0x40,
                    structure: 0x3333_3333,
                },
                decoded: true,
            }],
            available: 1,
            unavailable: 0,
        }),
    }));
    let tree = build(&document, &Catalog::new());
    let link = tree
        .rows
        .iter()
        .find(|row| row.label == "[0]" && row.detail.contains("block 2"))
        .expect("the map entry row");
    assert!(link.detail.contains("record 5"), "{}", link.detail);
    assert!(link.detail.contains("0x33333333"), "{}", link.detail);
    assert!(link.copy.contains("block 2"), "{}", link.copy);
    assert!(link.copy.contains("record 5"), "{}", link.copy);
    assert!(link.copy.contains("0x33333333"), "{}", link.copy);
}

#[test]
fn issues_are_reported_as_rows() {
    let mut document = document();
    document
        .issues
        .push("the alignment padding after block 1 is not zero".to_string());
    let tree = build(&document, &Catalog::new());
    // A note records an anomaly in a block that was read whole. The status is
    // structural, so it stays `decoded`; the note is still a row of its own.
    assert_eq!(tree.status, "decoded");
    assert_eq!(tree.issues.len(), 1);
    assert!(
        tree.rows
            .iter()
            .any(|row| row.label.contains("alignment padding"))
    );
}

/// A synthetic RBF0 payload: `screen` with a `kind` attribute, a text node,
/// an integer field and a nested `row`.
fn rbf0_bytes() -> Vec<u8> {
    fn u16v(value: u16) -> Vec<u8> {
        value.to_le_bytes().to_vec()
    }
    fn token(code: u8, index: u16) -> Vec<u8> {
        u16v(u16::from(code) << 12 | index)
    }
    fn named(name: &[u8]) -> Vec<u8> {
        let mut bytes = u16v(name.len() as u16);
        bytes.extend_from_slice(name);
        bytes
    }
    let mut count = token(1, 3);
    count.extend_from_slice(&named(b"count"));
    count.extend_from_slice(&3_i64.to_le_bytes());
    let mut row = token(0, 2);
    row.extend_from_slice(&named(b"row"));
    row.extend_from_slice(&[0; 4]);
    row.extend_from_slice(&u16v(0));
    row.extend_from_slice(&count);
    row.extend_from_slice(&u16v(0xFFFF));
    let mut body = u16v(0xFFFD);
    body.extend_from_slice(&5u32.to_le_bytes());
    body.extend_from_slice(b"note\0");
    body.extend_from_slice(&row);
    let mut attribute = token(6, 1);
    attribute.extend_from_slice(&named(b"kind"));
    attribute.extend_from_slice(&u16v(8));
    attribute.extend_from_slice(b"uiScreen");
    let mut root = token(0, 0);
    root.extend_from_slice(&named(b"screen"));
    root.extend_from_slice(&[0; 4]);
    root.extend_from_slice(&u16v(1));
    root.extend_from_slice(&attribute);
    root.extend_from_slice(&body);
    root.extend_from_slice(&u16v(0xFFFF));
    let mut bytes = b"RBF0".to_vec();
    bytes.extend_from_slice(&u16v(0xFFFB));
    bytes.extend_from_slice(&u16v(1));
    bytes.extend_from_slice(&root);
    bytes
}

fn rbf0_document() -> rbf::Document {
    rbf::decode(
        &rbf0_bytes(),
        &rbf::Limits::default(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a readable payload")
}

#[test]
fn an_rbf0_document_shows_elements_attributes_and_values() {
    let tree = build_rbf0(&rbf0_document());
    let labels: Vec<&str> = tree.rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(labels[0], "document");
    assert_eq!(labels[1], "screen");
    assert_eq!(labels[2], "@kind");
    assert_eq!(labels[3], "text");
    assert_eq!(labels[4], "row");
    assert_eq!(labels[5], "count");
    assert_eq!(labels[6], "name table");
    assert!(labels[7].starts_with("[0] "));
    assert_eq!(tree.status, "decoded");
    assert!(!tree.has_more);
    assert_eq!(tree.loaded, tree.rows.len());

    let depths: Vec<usize> = tree.rows.iter().map(|row| row.depth).collect();
    assert_eq!(depths, [0, 1, 2, 2, 2, 3, 1, 2, 2, 2, 2]);

    let attribute = tree
        .rows
        .iter()
        .find(|row| row.label == "@kind")
        .expect("the attribute row");
    assert_eq!(attribute.detail, "uiScreen");
    assert_eq!(attribute.tone, Tone::Accent);

    let count = tree
        .rows
        .iter()
        .find(|row| row.label == "count")
        .expect("the field row");
    assert!(count.detail.starts_with('3'), "{}", count.detail);
    assert!(count.detail.contains("integer"), "{}", count.detail);
}

#[test]
fn an_rbf0_row_copies_a_value_and_finds_it_by_filter() {
    let tree = build_rbf0(&rbf0_document());
    let attribute = tree
        .rows
        .iter()
        .find(|row| row.label == "@kind")
        .expect("the attribute row");
    assert_eq!(attribute.copy, "@kind = uiScreen");
    // A filter keeps the matching row and the elements that hold it.
    let shown = tree.visible(&HashSet::new(), "note");
    let labels: Vec<&str> = shown
        .iter()
        .map(|index| tree.rows[*index].label.as_str())
        .collect();
    assert_eq!(labels, ["document", "screen", "text"]);
}

/// A text node longer than the detail line may show is still copied whole:
/// the clipboard is not a rendering.
#[test]
fn an_rbf0_text_row_copies_the_whole_text() {
    fn u16v(value: u16) -> Vec<u8> {
        value.to_le_bytes().to_vec()
    }
    fn named(name: &[u8]) -> Vec<u8> {
        let mut bytes = u16v(name.len() as u16);
        bytes.extend_from_slice(name);
        bytes
    }
    let long = "x".repeat(300);
    let mut stored = long.as_bytes().to_vec();
    stored.push(0);
    let mut body = u16v(0xFFFD);
    body.extend_from_slice(&(stored.len() as u32).to_le_bytes());
    body.extend_from_slice(&stored);

    let mut root = u16v(0);
    root.extend_from_slice(&named(b"screen"));
    root.extend_from_slice(&[0; 4]);
    root.extend_from_slice(&u16v(0));
    root.extend_from_slice(&body);
    root.extend_from_slice(&u16v(0xFFFF));

    let mut bytes = b"RBF0".to_vec();
    bytes.extend_from_slice(&u16v(0xFFFB));
    bytes.extend_from_slice(&u16v(1));
    bytes.extend_from_slice(&root);
    let document = rbf::decode(
        &bytes,
        &rbf::Limits::default(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a readable payload");
    let tree = build_rbf0(&document);
    let row = tree
        .rows
        .iter()
        .find(|row| row.label == "text")
        .expect("the text row");
    assert_eq!(
        row.detail.chars().count(),
        MAX_RBF0_TEXT + 1,
        "{}",
        row.detail
    );
    assert!(row.detail.ends_with('…'));
    assert_eq!(row.copy, long);
}

/// Bytes that are not text are copied whole as well.
#[test]
fn an_rbf0_byte_value_copies_every_byte() {
    fn u16v(value: u16) -> Vec<u8> {
        value.to_le_bytes().to_vec()
    }
    fn named(name: &[u8]) -> Vec<u8> {
        let mut bytes = u16v(name.len() as u16);
        bytes.extend_from_slice(name);
        bytes
    }
    let raw = [0xFFu8; 16];
    let mut attribute = u16v((6u16 << 12) | 1);
    attribute.extend_from_slice(&named(b"blob"));
    attribute.extend_from_slice(&u16v(raw.len() as u16));
    attribute.extend_from_slice(&raw);

    let mut root = u16v(0);
    root.extend_from_slice(&named(b"screen"));
    root.extend_from_slice(&[0; 4]);
    root.extend_from_slice(&u16v(1));
    root.extend_from_slice(&attribute);
    root.extend_from_slice(&u16v(0xFFFF));

    let mut bytes = b"RBF0".to_vec();
    bytes.extend_from_slice(&u16v(0xFFFB));
    bytes.extend_from_slice(&u16v(1));
    bytes.extend_from_slice(&root);
    let document = rbf::decode(
        &bytes,
        &rbf::Limits::default(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a readable payload");
    let tree = build_rbf0(&document);
    let row = tree
        .rows
        .iter()
        .find(|row| row.label == "@blob")
        .expect("the byte value row");
    assert!(row.detail.contains("(4 more)"), "{}", row.detail);
    assert_eq!(row.copy.matches("FF").count(), 16, "{}", row.copy);
    assert!(!row.copy.contains("more"), "{}", row.copy);
}

#[test]
fn an_rbf0_document_that_stopped_reports_it_as_a_warning_row() {
    let mut bytes = rbf0_bytes();
    bytes.truncate(bytes.len() - 1);
    let document = rbf::decode(
        &bytes,
        &rbf::Limits::default(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a readable header");
    let tree = build_rbf0(&document);
    assert_eq!(tree.status, "failed");
    assert!(!tree.issues.is_empty());
    let warning = tree
        .rows
        .iter()
        .find(|row| row.label.starts_with("the parse stopped"))
        .expect("the failure row");
    assert_eq!(warning.tone, Tone::Warning);
}

/// A deeper synthetic RBF0 payload, so the viewer is exercised on two levels
/// of nesting, both number classes and two text nodes:
///
/// ```text
/// screen [@kind]
///   text "note"
///   count = 3      (integer)
///   ratio = 1.5    (double)
///   row
///     cell
///       label
///         text "hi"
/// ```
fn deep_rbf0_bytes() -> Vec<u8> {
    fn u16v(value: u16) -> Vec<u8> {
        value.to_le_bytes().to_vec()
    }
    fn u32v(value: u32) -> Vec<u8> {
        value.to_le_bytes().to_vec()
    }
    fn token(code: u8, index: u16) -> Vec<u8> {
        u16v(u16::from(code) << 12 | index)
    }
    fn named(name: &[u8]) -> Vec<u8> {
        let mut bytes = u16v(name.len() as u16);
        bytes.extend_from_slice(name);
        bytes
    }
    fn element(index: u16, name: &[u8], body: &[u8]) -> Vec<u8> {
        let mut bytes = token(0, index);
        bytes.extend_from_slice(&named(name));
        bytes.extend_from_slice(&u32v(0));
        bytes.extend_from_slice(&u16v(0));
        bytes.extend_from_slice(body);
        bytes.extend_from_slice(&u16v(0xFFFF));
        bytes
    }
    fn text(value: &[u8]) -> Vec<u8> {
        let mut bytes = u16v(0xFFFD);
        bytes.extend_from_slice(&u32v(value.len() as u32 + 1));
        bytes.extend_from_slice(value);
        bytes.push(0);
        bytes
    }
    fn value(code: u8, index: u16, name: &[u8], raw: &[u8]) -> Vec<u8> {
        let mut bytes = token(code, index);
        bytes.extend_from_slice(&named(name));
        bytes.extend_from_slice(raw);
        bytes
    }
    let label = element(6, b"label", &text(b"hi"));
    let cell = element(5, b"cell", &label);
    let row = element(4, b"row", &cell);
    let mut body = text(b"note");
    body.extend_from_slice(&value(1, 2, b"count", &3_i64.to_le_bytes()));
    body.extend_from_slice(&value(4, 3, b"ratio", &1.5_f64.to_le_bytes()));
    body.extend_from_slice(&row);
    let mut attribute = token(6, 1);
    attribute.extend_from_slice(&named(b"kind"));
    attribute.extend_from_slice(&u16v(8));
    attribute.extend_from_slice(b"uiScreen");
    let mut root = token(0, 0);
    root.extend_from_slice(&named(b"screen"));
    root.extend_from_slice(&u32v(0));
    root.extend_from_slice(&u16v(1));
    root.extend_from_slice(&attribute);
    root.extend_from_slice(&body);
    root.extend_from_slice(&u16v(0xFFFF));
    let mut bytes = b"RBF0".to_vec();
    bytes.extend_from_slice(&u16v(0xFFFB));
    bytes.extend_from_slice(&u16v(1));
    bytes.extend_from_slice(&root);
    bytes
}

fn deep_rbf0_document() -> rbf::Document {
    rbf::decode(
        &deep_rbf0_bytes(),
        &rbf::Limits::default(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a readable payload")
}

/// The rows a viewer draws on its first frame: nothing collapsed, no filter.
fn initial_rows(tree: &Tree) -> Vec<String> {
    tree.visible(&HashSet::new(), "")
        .into_iter()
        .map(|index| tree.rows[index].label.clone())
        .collect()
}

#[test]
fn a_fresh_rbf0_viewer_shows_the_root_and_every_child() {
    let tree = build_rbf0(&deep_rbf0_document());
    let labels = initial_rows(&tree);
    // An empty first frame with a full document is the defect this covers.
    assert_eq!(labels.len(), tree.rows.len());
    assert_eq!(
        &labels[..10],
        [
            "document", "screen", "@kind", "text", "count", "ratio", "row", "cell", "label", "text"
        ]
    );
    assert_eq!(labels[10], "name table");
    let depths: Vec<usize> = tree.rows.iter().take(10).map(|row| row.depth).collect();
    assert_eq!(depths, [0, 1, 2, 2, 2, 2, 2, 3, 4, 5]);
    assert!(tree.rows[1].expandable, "the root folds and unfolds");
    assert_eq!(tree.status, "decoded");
    assert!(!tree.has_more);
    assert_eq!(tree.loaded, tree.rows.len());
}

#[test]
fn rbf0_attributes_values_and_text_are_visible_rows() {
    let tree = build_rbf0(&deep_rbf0_document());
    let find = |label: &str| {
        tree.rows
            .iter()
            .find(|row| row.label == label)
            .unwrap_or_else(|| panic!("a {label} row"))
    };
    assert_eq!(find("@kind").detail, "uiScreen");
    assert_eq!(find("@kind").tone, Tone::Accent);
    assert!(
        find("count").detail.contains("integer"),
        "{}",
        find("count").detail
    );
    assert!(
        find("count").detail.starts_with('3'),
        "{}",
        find("count").detail
    );
    assert!(
        find("ratio").detail.contains("double"),
        "{}",
        find("ratio").detail
    );
    assert!(
        find("ratio").detail.starts_with("1.5"),
        "{}",
        find("ratio").detail
    );
    let texts: Vec<&str> = tree
        .rows
        .iter()
        .filter(|row| row.label == "text")
        .map(|row| row.detail.as_str())
        .collect();
    assert_eq!(texts, ["note", "hi"]);
}

#[test]
fn a_fresh_psin_viewer_shows_every_row() {
    let tree = build(&document(), &Catalog::new());
    let labels = initial_rows(&tree);
    assert_eq!(labels.len(), tree.rows.len());
    assert_eq!(labels[0], "schema");
    assert!(labels.iter().any(|label| label.starts_with("block 1")));
    assert!(labels.iter().any(|label| label.starts_with("record ")));
}

#[test]
fn an_rbf0_filter_that_matches_nothing_shows_no_row() {
    let tree = build_rbf0(&deep_rbf0_document());
    assert!(tree.visible(&HashSet::new(), "no-such-row").is_empty());
    // The empty query is the first-frame case and keeps every row.
    assert_eq!(initial_rows(&tree).len(), tree.rows.len());
}

#[test]
fn the_rbf0_walk_reaches_every_row_through_pages() {
    let document = deep_rbf0_document();
    let whole: Vec<String> = build_rbf0_page_with(&document, 0, usize::MAX)
        .rows
        .iter()
        .map(|row| row.label.clone())
        .collect();
    assert!(whole.len() > 4, "the document spans more than one page");
    let first = build_rbf0_page_with(&document, 0, 4);
    let labels: Vec<&str> = first.rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(labels, ["document", "screen", "@kind", "text"]);
    assert!(first.has_more);
    let paged = page_walk(|skip| build_rbf0_page_with(&document, skip, 4));
    assert_eq!(paged, whole);
}

#[test]
fn a_page_that_ends_exactly_on_the_last_row_is_complete() {
    let document = deep_rbf0_document();
    let total = build_rbf0_page_with(&document, 0, usize::MAX).rows.len();
    let tree = build_rbf0_page_with(&document, 0, total);
    assert_eq!(tree.rows.len(), total);
    assert!(!tree.has_more, "a page holding every row has no more");
    assert_eq!(tree.loaded, total);
}

#[test]
fn a_failed_rbf0_document_still_shows_the_rows_it_reached() {
    let mut bytes = deep_rbf0_bytes();
    bytes.truncate(bytes.len() - 1);
    let document = rbf::decode(
        &bytes,
        &rbf::Limits::default(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a readable header");
    let tree = build_rbf0(&document);
    assert_eq!(tree.status, "failed");
    assert!(!tree.rows.is_empty());
    assert!(!tree.issues.is_empty());
    let labels = initial_rows(&tree);
    assert!(labels.iter().any(|label| label == "text"), "{labels:?}");
    assert!(
        labels
            .iter()
            .any(|label| label.starts_with("the parse stopped")),
        "{labels:?}"
    );
}

#[test]
fn an_empty_rbf0_document_is_never_an_empty_frame() {
    let mut root = token(0, 0);
    root.extend_from_slice(&named(b"r"));
    root.extend_from_slice(&[0; 4]);
    root.extend_from_slice(&0u16.to_le_bytes());
    root.extend_from_slice(&0xFFFFu16.to_le_bytes());
    let mut bytes = b"RBF0".to_vec();
    bytes.extend_from_slice(&0xFFFBu16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&root);
    let document = rbf::decode(
        &bytes,
        &rbf::Limits::default(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("a readable payload");
    let tree = build_rbf0(&document);
    let labels = initial_rows(&tree);
    assert_eq!(labels[0], "document");
    assert_eq!(labels[1], "r");
    assert!(labels.contains(&"name table".to_string()));
}

/// The token and name builders the empty-document test needs.
fn token(code: u8, index: u16) -> Vec<u8> {
    (u16::from(code) << 12 | index).to_le_bytes().to_vec()
}

fn named(name: &[u8]) -> Vec<u8> {
    let mut bytes = (name.len() as u16).to_le_bytes().to_vec();
    bytes.extend_from_slice(name);
    bytes
}

fn resource_document() -> lforge_rage9::odrp::Document {
    let field = Field {
        name: 0xaaaa_0002,
        offset: 0,
        type_word: 0x42u32,
        auxiliary: 0,
    };
    lforge_rage9::odrp::Document {
        header: lforge_rage9::odrp::Header {
            object_type: 0x7a,
            root_block: 1,
            structures: 1,
            enums: 0,
            blocks: 2,
            unknown: 0,
            system_pages: 1,
            graphics_pages: 0,
            page_map: 0x100,
            extra_pointer: None,
        },
        structures: vec![lforge_rage9::psin::pso::Structure {
            name: 0x1111_1111,
            signature: 0x2222_2222,
            flags: 0x300,
            size: 8,
            fields: vec![field],
        }],
        enums: Vec::new(),
        blocks: vec![
            lforge_rage9::odrp::Block {
                index: 1,
                id: 0x1111_1111,
                offset: 0x80,
                len: 8,
                segment: lforge_rage9::resource::Segment::System,
                content: Content::Records {
                    structure: 0x1111_1111,
                    stride: 8,
                    total: 1,
                    records: vec![Record {
                        offset: 0x80,
                        structure: 0x1111_1111,
                        fields: vec![FieldValue {
                            field,
                            extent: Some(8),
                            value: Value::Text(lforge_rage9::psin::pso::TextValue {
                                word: 2,
                                resolution: lforge_rage9::psin::pso::Resolution::Located(
                                    lforge_rage9::psin::pso::Location {
                                        block: 2,
                                        offset: 0,
                                        len: 16,
                                    },
                                ),
                                text: Ok("A label".to_string()),
                            }),
                        }],
                    }],
                },
            },
            lforge_rage9::odrp::Block {
                index: 2,
                id: 0x10,
                offset: 0x90,
                len: 8,
                segment: lforge_rage9::resource::Segment::System,
                content: Content::Pool {
                    kind: lforge_rage9::psin::pso::PoolKind::Text,
                    total: 1,
                    entries: vec![lforge_rage9::psin::pso::PoolEntry::Text(
                        "A label".to_string(),
                    )],
                },
            },
        ],
        roots: vec![1],
        issues: Vec::new(),
        unsupported_blocks: 0,
        unresolved_references: 0,
        truncated: false,
    }
}

#[test]
fn a_resource_document_has_visible_rows_and_its_text() {
    let tree = build_odrp(&resource_document(), &Catalog::new());
    assert!(!tree.rows.is_empty());
    let labels: Vec<&str> = tree.rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(labels[0], "header");
    assert!(labels.contains(&"schema"));
    assert!(labels.contains(&"blocks"));
    assert!(labels.contains(&"roots"));
    assert_eq!(tree.status, "decoded");
    assert!(
        tree.rows.iter().any(|row| row.detail.contains("A label")),
        "{:?}",
        tree.rows.iter().map(|row| &row.detail).collect::<Vec<_>>()
    );
    assert!(tree.summary.contains("texts"));
}

#[test]
fn a_resource_block_names_its_segment_and_offset() {
    let tree = build_odrp(&resource_document(), &Catalog::new());
    let block = tree
        .rows
        .iter()
        .find(|row| row.label.starts_with("block 1"))
        .expect("a block row");
    assert!(block.label.contains("system 0x80"), "{}", block.label);
}

#[test]
fn a_resource_row_past_the_first_page_is_reachable() {
    let document = resource_document();
    let whole: Vec<String> = build_odrp_page_with(&document, &Catalog::new(), 0, usize::MAX)
        .rows
        .iter()
        .map(|row| row.label.clone())
        .collect();
    let paged = page_walk(|skip| build_odrp_page_with(&document, &Catalog::new(), skip, 2));
    assert!(whole.len() > 2, "the document spans more than one page");
    assert_eq!(paged, whole);
}

/// A document whose first field is named by `hash`.
fn document_named(hash: u32) -> Document {
    let mut document = document();
    document.structures[0].fields[0].name = hash;
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a structure block");
    };
    records[0].fields[0].field.name = hash;
    document
}

#[test]
fn an_ambiguous_hash_names_no_spelling_and_gives_its_count() {
    // A constructed collision: both spellings are the same identifier hash.
    let hash = lforge_rage9::schema::identifier_hash(b"aqaa");
    assert_eq!(hash, lforge_rage9::schema::identifier_hash(b"elue"));
    let mut catalog = Catalog::new();
    catalog.insert("aqaa", lforge_rage9::schema::Source::Dictionary);
    catalog.insert("elue", lforge_rage9::schema::Source::Executable);
    let tree = build(&document_named(hash), &catalog);
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.starts_with(&format!("0x{hash:08X}")))
        .expect("the field row");
    assert!(row.label.contains("ambiguous"), "{}", row.label);
    assert!(row.label.contains("2 candidates"), "{}", row.label);
    // Neither spelling may lead the row: that would read as the answer.
    assert!(!row.label.contains("aqaa"), "{}", row.label);
    assert!(!row.label.contains("elue"), "{}", row.label);
}

#[test]
fn a_field_uses_the_structure_context_when_one_is_recorded() {
    use lforge_rage9::rpf::names::{NameContext, StringTable, TableEntry, Use};

    let hash = lforge_rage9::schema::identifier_hash(b"aqaa");
    let document = document_named(hash);
    let owner = NameContext::structure(document.structures[0].name);
    let mut table = StringTable::default();
    for (name, context) in [("aqaa", None), ("elue", Some(owner))] {
        table.add(TableEntry {
            name: name.into(),
            uses: Use::IDENTIFIER,
            declared: None,
            context,
        });
    }
    let tree = build(&document, &Catalog::from_table(&table));
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.starts_with(&format!("0x{hash:08X}")))
        .expect("the field row");
    assert!(row.label.contains("elue"), "{}", row.label);
    assert!(!row.label.contains("aqaa"), "{}", row.label);
}

#[test]
fn an_adjudicated_identity_is_shown_without_a_marker() {
    let hash = lforge_rage9::schema::identifier_hash(b"fRainbow");
    let mut catalog = Catalog::new();
    assert!(catalog.insert_adjudicated(
        hash,
        "fRainbow",
        "the layout matches the documented order"
    ));
    let tree = build(&document_named(hash), &catalog);
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.starts_with(&format!("0x{hash:08X}")))
        .expect("the field row");
    assert!(row.label.contains("fRainbow"), "{}", row.label);
    assert!(!row.label.contains("verified"), "{}", row.label);

    let candidates = names("fRainbow\n");
    let tree = build(&document_named(hash), &candidates);
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.starts_with(&format!("0x{hash:08X}")))
        .expect("the field row");
    assert!(!row.label.contains("verified"), "{}", row.label);
}

#[test]
fn the_filter_finds_a_row_by_a_candidate_name() {
    let hash = lforge_rage9::schema::identifier_hash(b"fRainbow");
    let tree = build(&document_named(hash), &names("fRainbow\n"));
    let shown = tree.visible(&HashSet::new(), "frainbow");
    assert!(shown.len() >= 2, "{shown:?}");
    assert!(
        shown
            .iter()
            .any(|index| tree.rows[*index].label.contains(&format!("0x{hash:08X}")))
    );
}

#[test]
fn an_unresolved_field_shows_the_hash_and_no_name() {
    let tree = build(&document_named(0x0bad_0001), &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.contains("0x0BAD0001"))
        .expect("the field row");
    assert_eq!(row.label, "0x0BAD0001");
}

/// The rows a real payload produces, against a real name file.
///
/// Ignored by default: it needs a decoded metadata payload and, optionally, a
/// schema name file. Set `LF_TEST_METADATA_FILE`, `LF_TEST_SCHEMA_NAMES` and
/// `LF_TEST_EXPECT_NAMED` (the fewest named rows the document must show), then
/// run `cargo test -p lforge-desktop rows_carry_the_name_state -- --ignored
/// --nocapture`.
#[test]
#[ignore = "requires LF_TEST_METADATA_FILE (and optionally LF_TEST_SCHEMA_NAMES)"]
fn rows_carry_the_name_state_of_a_real_document() {
    let path = std::env::var("LF_TEST_METADATA_FILE")
        .expect("set LF_TEST_METADATA_FILE to a decoded metadata payload");
    let bytes = std::fs::read(&path).expect("the payload");
    let document = lforge_core::metadata::decode_with_split(&bytes, None).expect("a document");
    let mut catalog = Catalog::new();
    if let Ok(names) = std::env::var("LF_TEST_SCHEMA_NAMES") {
        catalog.merge(Catalog::read(std::path::Path::new(&names)).expect("a name file"));
    }
    let (tree, hashes) = match &document {
        lforge_core::metadata::Document::Pso(inner) => (build(inner, &catalog), true),
        lforge_core::metadata::Document::Pmap(inner) => (build_pmap(inner, &catalog), true),
        lforge_core::metadata::Document::Odrp(inner) => (build_odrp(inner, &catalog), true),
        lforge_core::metadata::Document::Rbf0(inner) => (build_rbf0(inner), false),
    };
    let named = tree
        .rows
        .iter()
        .filter(|row| row.label.contains('\u{00B7}'))
        .count();
    println!(
        "{} rows, status {tree_status}, {named} rows showing a name",
        tree.rows.len(),
        tree_status = tree.status
    );
    for row in tree.rows.iter().take(20) {
        println!("{}{}  |  {}", "  ".repeat(row.depth), row.label, row.detail);
    }
    assert!(!tree.rows.is_empty(), "the document produced no rows");
    assert_eq!(
        tree.status,
        document.status(),
        "the tree and the document disagree on the decode status"
    );
    if hashes {
        // The stored hash is the identity, so a decoded schema document shows
        // at least one row that begins with it.
        assert!(
            tree.rows.iter().any(|row| row.label.starts_with("0x")),
            "no row carries a stored hash"
        );
    }
    if let Ok(expected) = std::env::var("LF_TEST_EXPECT_NAMED") {
        let expected: usize = expected.parse().expect("a number");
        assert!(
            named >= expected,
            "the viewer showed {named} named rows, fewer than the {expected} expected"
        );
    }
}

#[test]
fn an_opaque_value_and_a_wide_bitset_are_rows() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a structure block");
    };
    records[0].fields[0].value = Value::Opaque {
        code: 0x14,
        upper: 0,
        auxiliary: 0,
        width: 4,
        raw: vec![0x50, 0, 0, 0],
    };
    records[0].fields[1].value = Value::Bitset(lforge_rage9::psin::pso::Bitset {
        bytes: vec![0x21; 28],
        bit_count: Some(205),
        width: 28,
        lane: 4,
        enumeration: 0,
    });
    let tree = build(&document, &Catalog::new());
    let opaque = tree
        .rows
        .iter()
        .find(|row| row.detail.contains("opaque"))
        .expect("the opaque row");
    assert!(opaque.detail.contains("0x0014"), "{}", opaque.detail);
    assert!(opaque.detail.contains("4 B"), "{}", opaque.detail);
    assert_eq!(opaque.tone, Tone::Warning);
    let bitset = tree
        .rows
        .iter()
        .find(|row| row.detail.contains("bitset"))
        .expect("the bit set row");
    assert!(bitset.detail.contains("205 bits"), "{}", bitset.detail);
    assert!(bitset.detail.contains("28 bytes kept"), "{}", bitset.detail);
    assert!(bitset.detail.contains("0, 5"), "{}", bitset.detail);
}

/// A value wider than the detail line keeps every byte on the clipboard.
#[test]
fn a_sixteen_byte_opaque_value_copies_every_byte() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a structure block");
    };
    records[0].fields[0].value = Value::Opaque {
        code: 0x14,
        upper: 0,
        auxiliary: 0,
        width: 16,
        raw: (0u8..16).collect(),
    };
    let tree = build(&document, &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.detail.contains("opaque"))
        .expect("the opaque row");
    assert!(row.detail.ends_with("(4 more)"), "{}", row.detail);
    assert!(row.copy.ends_with("0E 0F"), "{}", row.copy);
    assert!(!row.copy.contains("more"), "{}", row.copy);
}

#[test]
fn a_qualified_type_word_is_shown_whole() {
    let mut document = document();
    let Content::Records { records, .. } = &mut document.blocks[0].content else {
        panic!("a structure block");
    };
    records[0].fields[0].value = Value::Opaque {
        code: 0x5a,
        upper: 1,
        auxiliary: 0,
        width: 8,
        raw: vec![1, 2, 3, 4, 5, 6, 7, 8],
    };
    let tree = build(&document, &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.detail.contains("opaque"))
        .expect("the opaque row");
    assert!(row.detail.contains("0x005A"), "{}", row.detail);
    assert!(row.detail.contains("qualifier 0x0001"), "{}", row.detail);
}

use lforge_rage9::psin::pmap::{self, Definition, EnumMember, Enumeration};

fn field(name: u32, kind: u8, qualifier: u8, offset: u16) -> pmap::Field {
    pmap::Field {
        reference: 0,
        name,
        kind,
        qualifier,
        offset,
    }
}

fn pmap_document() -> pmap::Document {
    let structure = pmap::Structure {
        subtype: 0,
        size: 8,
        fields: vec![
            field(0x0000_0001, 0x00, 0, 0),
            field(0x0000_0002, 0x0C, 1, 1),
            field(0x0000_0003, 0x0B, 2, 4),
            field(0x0000_0004, 0x0B, 2, 6),
        ],
        trailer: 0,
    };
    pmap::Document {
        mode: 3,
        second: 0,
        types: vec![
            pmap::TypeEntry {
                id: 0x0010_0000,
                signature: 0xAAAA_AAAA,
                definition: Definition::Structure(structure.clone()),
            },
            pmap::TypeEntry {
                id: 0x2000_0000,
                signature: 0xBBBB_BBBB,
                definition: Definition::Enumeration(Enumeration {
                    subtype: 0,
                    members: vec![EnumMember {
                        name: 0x0101_0101,
                        value: 2,
                    }],
                }),
            },
        ],
        blocks: vec![
            pmap::BlockContent {
                block: pmap::Block {
                    index: 1,
                    id: 1,
                    offset: 0x10,
                    len: 10,
                },
                content: pmap::Content::Names(vec![pmap::NameEntry {
                    offset: 0,
                    text: Ok("chassis".to_string()),
                }]),
            },
            pmap::BlockContent {
                block: pmap::Block {
                    index: 2,
                    id: 0x0010_0000,
                    offset: 0x30,
                    len: 8,
                },
                content: pmap::Content::Instances {
                    structure: 0x0010_0000,
                    size: 8,
                    total: 1,
                    records: vec![pmap::Instance {
                        index: 0,
                        offset: 0x30,
                        fields: vec![
                            pmap::InstanceField {
                                field: structure.fields[0],
                                extent: 1,
                                value: pmap::Value::Bool(true),
                            },
                            pmap::InstanceField {
                                field: structure.fields[1],
                                extent: 1,
                                value: pmap::Value::Opaque {
                                    width: 1,
                                    bytes: vec![0xDE, 0xAD],
                                },
                            },
                            pmap::InstanceField {
                                field: structure.fields[2],
                                extent: 2,
                                value: pmap::Value::Name {
                                    word: 0x0000_0001,
                                    block: 1,
                                    offset: 0,
                                    text: Ok("chassis".to_string()),
                                },
                            },
                            pmap::InstanceField {
                                field: structure.fields[3],
                                extent: 2,
                                value: pmap::Value::Name {
                                    word: 0x0000_0001,
                                    block: 1,
                                    offset: 0x7FFF,
                                    text: Err(pmap::NameFault::OffsetPastTable),
                                },
                            },
                        ],
                    }],
                },
            },
            pmap::BlockContent {
                block: pmap::Block {
                    index: 3,
                    id: 0x0F,
                    offset: 0x40,
                    len: 4,
                },
                content: pmap::Content::Opaque { reason: None },
            },
        ],
        identifiers: vec![pmap::Identifiers {
            tag: *b"STDN",
            leading: None,
            tables: vec![pmap::IdentifierTable {
                id: None,
                entries: vec![[0x11; 16]],
            }],
            parsed: true,
            body_len: 16,
        }],
        truncated: false,
        issues: vec!["a note".to_string()],
    }
}

#[test]
fn pmap_rows_walk_the_schema_then_the_blocks() {
    let tree = build_pmap(&pmap_document(), &Catalog::new());
    assert_eq!(tree.status, "decoded");
    assert!(tree.summary.contains("2 types"), "{}", tree.summary);
    assert!(
        tree.summary.contains("1 instance blocks"),
        "{}",
        tree.summary
    );
    assert!(tree.summary.contains("1 records"), "{}", tree.summary);
    let labels: Vec<&str> = tree.rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(labels[0], "schema");
    assert!(labels.contains(&"structure 0x00100000"));
    assert!(labels.contains(&"enum 0x20000000"));
    assert!(labels.contains(&"member 0x01010101"));
    assert!(labels.contains(&"instances"));
    assert!(labels.contains(&"block 1  \u{00B7}  name table"));
    assert!(labels.contains(&"block 2  \u{00B7}  records"));
    assert!(labels.contains(&"block 3  \u{00B7}  opaque"));
    assert!(labels.contains(&"identifiers"));
    assert!(labels.contains(&"issues"));
    // The schema group holds the structure and enum, so it expands.
    assert!(tree.rows[0].expandable);
}

#[test]
fn a_pmap_structure_row_states_its_size_and_signature() {
    let tree = build_pmap(&pmap_document(), &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.label == "structure 0x00100000")
        .expect("the structure row");
    assert!(row.detail.contains("8 bytes, 4 fields"), "{}", row.detail);
    assert!(row.detail.contains("0xAAAAAAAA"), "{}", row.detail);
    assert!(row.expandable);
    let field = tree
        .rows
        .iter()
        .find(|row| row.label == "0x00000001")
        .expect("the flag field row");
    assert!(field.detail.contains("kind 0x00"), "{}", field.detail);
    assert!(field.detail.contains("1 B"), "{}", field.detail);
}

#[test]
fn a_pmap_descriptor_field_says_it_has_no_storage() {
    let mut document = pmap_document();
    let Definition::Structure(structure) = &mut document.types[0].definition else {
        panic!("a structure type");
    };
    structure.fields.push(pmap::Field {
        reference: 0x0010_0000,
        name: 0x100,
        kind: 0x00,
        qualifier: 0,
        offset: 8,
    });
    let tree = build_pmap(&document, &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.contains("element descriptor"))
        .expect("the descriptor row");
    assert!(row.detail.contains("no storage"), "{}", row.detail);
}

#[test]
fn a_pmap_opaque_value_keeps_its_exact_bytes() {
    let tree = build_pmap(&pmap_document(), &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.depth == 3 && row.label == "0x00000002")
        .expect("the opaque value row");
    assert!(
        row.detail.contains("value not established"),
        "{}",
        row.detail
    );
    assert!(row.detail.contains("DE AD"), "{}", row.detail);
    assert_eq!(row.tone, Tone::Muted);
}

#[test]
fn a_pmap_opaque_value_copies_every_byte() {
    let mut document = pmap_document();
    let pmap::Content::Instances { records, .. } = &mut document.blocks[1].content else {
        panic!("an instance block");
    };
    records[0].fields[1].value = pmap::Value::Opaque {
        width: 16,
        bytes: (0u8..16).collect(),
    };
    records[0].fields[1].extent = 16;
    let tree = build_pmap(&document, &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.depth == 3 && row.label == "0x00000002")
        .expect("the opaque value row");
    assert!(row.detail.contains("(4 more)"), "{}", row.detail);
    assert!(row.copy.contains("0E 0F"), "{}", row.copy);
    assert!(!row.copy.contains("more"), "{}", row.copy);
}

#[test]
fn a_pmap_resolved_name_is_an_accent_and_a_fault_a_warning() {
    let tree = build_pmap(&pmap_document(), &Catalog::new());
    let resolved = tree
        .rows
        .iter()
        .find(|row| row.depth == 3 && row.label == "0x00000003")
        .expect("the resolved name row");
    assert!(
        resolved.detail.contains("\"chassis\""),
        "{}",
        resolved.detail
    );
    assert_eq!(resolved.tone, Tone::Accent);
    let fault = tree
        .rows
        .iter()
        .find(|row| row.depth == 3 && row.label == "0x00000004")
        .expect("the name fault row");
    assert!(
        fault.detail.contains("no name entry starts at the offset"),
        "{}",
        fault.detail
    );
    assert_eq!(fault.tone, Tone::Warning);
}

#[test]
fn a_pmap_record_states_its_index_and_offset() {
    let tree = build_pmap(&pmap_document(), &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.starts_with("record 0"))
        .expect("the record row");
    assert_eq!(row.detail, "4 fields");
    assert!(row.expandable);
}

#[test]
fn a_pmap_name_table_shows_each_string_at_its_offset() {
    let tree = build_pmap(&pmap_document(), &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.label == "0x0" && row.detail.contains("chassis"))
        .expect("the string row");
    assert_eq!(row.detail, "\"chassis\"");
}

#[test]
fn a_pmap_opaque_block_reason_is_a_warning() {
    let mut document = pmap_document();
    document.blocks[2].content = pmap::Content::Opaque {
        reason: Some("the block id has no grammar here".to_string()),
    };
    let tree = build_pmap(&document, &Catalog::new());
    // A block the decoder could not read as records makes the document partial.
    assert_eq!(tree.status, "partial");
    let row = tree
        .rows
        .iter()
        .find(|row| row.label.contains("opaque"))
        .expect("the opaque block row");
    assert_eq!(row.tone, Tone::Warning);
    assert_eq!(row.detail, "the block id has no grammar here");
}

#[test]
fn a_pmap_identifier_section_shows_its_tables() {
    let tree = build_pmap(&pmap_document(), &Catalog::new());
    let row = tree
        .rows
        .iter()
        .find(|row| row.label == "STDN")
        .expect("the identifier section row");
    assert!(row.detail.contains("1 tables"), "{}", row.detail);
    assert!(row.detail.contains("1 entries"), "{}", row.detail);
    let table = tree
        .rows
        .iter()
        .find(|row| row.detail.contains("16 B each"))
        .expect("the identifier table row");
    assert_eq!(table.label, "table");
}

#[test]
fn a_pmap_row_past_the_first_page_is_reachable() {
    let document = pmap_document();
    let whole: Vec<String> = build_pmap_page_with(&document, &Catalog::new(), 0, usize::MAX)
        .rows
        .iter()
        .map(|row| row.label.clone())
        .collect();
    let first = build_pmap_page_with(&document, &Catalog::new(), 0, 3);
    assert_eq!(first.rows.len(), 3);
    assert!(
        first.has_more,
        "a three-row page holds part of the document"
    );
    let paged = page_walk(|skip| build_pmap_page_with(&document, &Catalog::new(), skip, 3));
    assert_eq!(paged, whole);
}

#[test]
fn a_pmap_document_with_no_instances_says_so() {
    let mut document = pmap_document();
    document.blocks.clear();
    let tree = build_pmap(&document, &Catalog::new());
    let instances = tree
        .rows
        .iter()
        .find(|row| row.label == "instances")
        .expect("the instances group");
    assert!(!instances.expandable);
    assert!(instances.detail.contains("0 records decoded"));
}
