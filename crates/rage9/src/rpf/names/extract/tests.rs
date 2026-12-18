//! Synthetic documents only; no game bytes.

use super::*;

fn limits() -> Limits {
    Limits {
        min_len: 4,
        max_run_bytes: 64 * 1024 * 1024,
        dedupe_window: 10_000,
    }
}

fn has(extracted: &Extracted, text: &str) -> bool {
    extracted
        .candidates
        .iter()
        .any(|candidate| candidate.text == text)
}

fn hash_values(extracted: &Extracted) -> Vec<(Class, u64)> {
    extracted
        .hashes
        .iter()
        .map(|hash| (hash.key.class(), hash.key.value()))
        .collect()
}

#[test]
fn xml_extracts_names_values_and_cdata() {
    let document = br#"<?xml version="1.0"?>
<map_data version="2" xmlns:t="urn:test">
  <t:entry name="prop_tree_01" reference="levels/americas/props_tree.rpf">
    <description><![CDATA[a cdata value]]></description>
    text content
  </t:entry>
</map_data>"#;
    let extracted = extract(Kind::Xml, document, limits());
    assert!(extracted.parsed);
    assert!(extracted.warnings.is_empty());
    for expected in [
        "map_data",
        "version",
        "t:entry",
        "entry",
        "name",
        "prop_tree_01",
        "reference",
        "levels/americas/props_tree.rpf",
        "description",
        "a cdata value",
        "text content",
        "text",
        "content",
    ] {
        assert!(has(&extracted, expected), "{expected} missing");
    }
    let origin = extracted
        .candidates
        .iter()
        .find(|candidate| candidate.text == "prop_tree_01")
        .map(|candidate| candidate.origin);
    assert_eq!(origin, Some(Origin::AttributeValue));
}

#[test]
fn json_walks_objects_and_arrays() {
    let document = br#"{
        "name": "prop_cone_01",
        "nested": {"path": "levels/props.rpf", "list": ["texture/grass.dds", "audio.wav"]},
        "count": 5
    }"#;
    let extracted = extract(Kind::Json, document, limits());
    assert!(extracted.parsed);
    for expected in [
        "name",
        "prop_cone_01",
        "nested",
        "path",
        "levels/props.rpf",
        "list",
        "texture/grass.dds",
        "audio.wav",
        "count",
    ] {
        assert!(has(&extracted, expected), "{expected} missing");
    }
}

#[test]
fn json_numbers_are_not_hashes_without_a_hint() {
    let document = br#"{"a": 123456789, "hash": "0x0123456789ABCDEF", "key32": 305419896}"#;
    let extracted = extract(Kind::Json, document, limits());
    let values = hash_values(&extracted);
    assert!(values.contains(&(Class::Hash64, 0x0123_4567_89AB_CDEF)));
    assert!(values.contains(&(Class::Key32, 0x1234_5678)));
    assert!(!values.contains(&(Class::Key32, 123_456_789)));
}

#[test]
fn utf16le_text_spans_chunks() {
    let text = "levels/americas/props_tree.rpf";
    let encoded: Vec<u8> = text
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    let mut scanner = Scanner::new(Kind::Text(Encoding::Utf16Le), limits());
    let mut collected = Vec::new();
    for chunk in encoded.chunks(3) {
        scanner.push(chunk);
        collected.extend(scanner.drain());
    }
    scanner.finish();
    collected.extend(scanner.drain());
    assert!(
        collected.iter().any(|candidate| candidate.text == text),
        "{collected:?}"
    );
}

#[test]
fn binary_candidates_survive_every_split_point() {
    let bytes = b"\x00\x01name/prop_tree_01.dds\x00\x02";
    for split in 1..bytes.len() - 1 {
        let mut scanner = Scanner::new(Kind::Binary, limits());
        let mut collected = Vec::new();
        scanner.push(&bytes[..split]);
        collected.extend(scanner.drain());
        scanner.push(&bytes[split..]);
        scanner.finish();
        collected.extend(scanner.drain());
        assert!(
            collected
                .iter()
                .any(|candidate| candidate.text == "name/prop_tree_01.dds"),
            "split at {split}"
        );
    }
}

#[test]
fn utf8_multibyte_survives_a_split() {
    let bytes = "prop_café.rpf".as_bytes();
    for split in 1..bytes.len() {
        let mut scanner = Scanner::new(Kind::Binary, limits());
        let mut collected = Vec::new();
        scanner.push(&bytes[..split]);
        collected.extend(scanner.drain());
        scanner.push(&bytes[split..]);
        scanner.finish();
        collected.extend(scanner.drain());
        assert!(
            collected
                .iter()
                .any(|candidate| candidate.text == "prop_café.rpf"),
            "split at {split}"
        );
    }
}

#[test]
fn hex_literals_need_a_prefix_or_a_named_field() {
    assert!(hash_literal("0x0123456789ABCDEF", None).is_some());
    assert!(hash_literal("0123456789ABCDEF", None).is_none());
    assert!(hash_literal("0123456789ABCDEF", Some("name_hash")).is_some());
    assert!(hash_literal("1234567890123456", Some("name_hash")).is_none());
    assert!(hash_literal("0x1234", None).is_none());
    assert!(
        hash_literal("0x0123456789ABCDEF", None)
            .is_some_and(|hash| hash.key == Key::Hash64(0x0123_4567_89AB_CDEF))
    );
}

#[test]
fn ini_sections_and_keys() {
    let document = b"; comment\n[props]\nmodel = prop_tree_01.ydr\nvalue=levels/props.rpf\n";
    let extracted = extract(Kind::Ini, document, limits());
    assert!(extracted.parsed);
    for expected in [
        "props",
        "model",
        "prop_tree_01.ydr",
        "value",
        "levels/props.rpf",
    ] {
        assert!(has(&extracted, expected), "{expected} missing");
    }
}

#[test]
fn delimited_fields_respect_quotes() {
    let document = b"name,path\n\"prop, one\",levels/a.rpf\n";
    let extracted = extract(Kind::Delimited(b','), document, limits());
    assert!(extracted.parsed);
    assert!(has(&extracted, "prop, one"));
    assert!(has(&extracted, "levels/a.rpf"));
    assert!(!has(&extracted, "\"prop, one\""));
}

#[test]
fn a_broken_document_is_scanned_and_reported() {
    let document = b"<root><unclosed>text/inside.rpf";
    let extracted = extract(Kind::Xml, document, limits());
    assert!(!extracted.parsed);
    assert!(!extracted.warnings.is_empty());
    assert!(has(&extracted, "text/inside.rpf"));
}

#[test]
fn detection_prefers_signatures_over_extensions() {
    assert_eq!(detect(b"{\"a\":1}", Some("xml")), Kind::Json);
    assert_eq!(detect(b"<?xml version=\"1.0\"?>", Some("json")), Kind::Xml);
    assert_eq!(detect(b"MZ\x90\x00", Some("exe")), Kind::Binary);
    assert_eq!(detect(b"hello\nworld\n", None), Kind::Text(Encoding::Utf8));
}

fn rbf0_document() -> Vec<u8> {
    fn token(code: u8, index: u16) -> Vec<u8> {
        (u16::from(code) << 12 | index).to_le_bytes().to_vec()
    }
    fn named(name: &[u8]) -> Vec<u8> {
        let mut bytes = (name.len() as u16).to_le_bytes().to_vec();
        bytes.extend_from_slice(name);
        bytes
    }
    fn text(value: &[u8]) -> Vec<u8> {
        let mut bytes = 0xFFFDu16.to_le_bytes().to_vec();
        bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
        bytes.extend_from_slice(value);
        bytes
    }
    let mut body = token(0, 0);
    body.extend_from_slice(&named(b"map_data"));
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&text(b"levels/props.rpf"));
    body.extend_from_slice(&0xFFFFu16.to_le_bytes());
    let mut bytes = b"RBF0".to_vec();
    bytes.extend_from_slice(&0xFFFBu16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&body);
    bytes
}

#[test]
fn rbf0_names_and_text_values_are_extracted() {
    let extracted = extract(Kind::Rbf0, &rbf0_document(), limits());
    assert!(extracted.parsed);
    assert!(has(&extracted, "map_data"));
    assert!(has(&extracted, "levels/props.rpf"));
}

#[test]
fn every_candidate_of_a_document_is_kept_however_many_there_are() {
    let mut document = String::from("<root>");
    for index in 0..2000 {
        document.push_str(&format!("<v x=\"levels/props/{index:04}.ytd\"/>"));
    }
    document.push_str("</root>");
    let mut limits = limits();
    limits.dedupe_window = 1;
    let extracted = extract(Kind::Xml, document.as_bytes(), limits);
    assert!(extracted.parsed);
    for index in 0..2000 {
        assert!(
            has(&extracted, &format!("levels/props/{index:04}.ytd")),
            "value {index} is reported"
        );
    }
    assert_eq!(extracted.oversize, 0);
}

#[test]
fn a_value_longer_than_the_old_length_limit_is_kept_whole() {
    let long: String = "names/".chars().chain("a".repeat(4096).chars()).collect();
    let document = format!("<root><v x=\"{long}\"/></root>");
    let extracted = extract(Kind::Xml, document.as_bytes(), limits());
    assert!(extracted.parsed);
    assert!(
        has(&extracted, &long),
        "the value is stored as it is, not up to a length bound"
    );
}

#[test]
fn a_run_longer_than_the_memory_bound_is_counted_and_not_hidden() {
    let long = "a".repeat(1024);
    let mut limits = limits();
    limits.max_run_bytes = 64;
    let extracted = extract(Kind::Binary, long.as_bytes(), limits);
    assert!(!has(&extracted, &long));
    assert_eq!(extracted.oversize, 1, "the run is reported as oversize");
}

#[test]
fn a_text_reported_twice_after_the_dedupe_window_is_not_lost() {
    let mut limits = limits();
    limits.dedupe_window = 1;
    let mut scanner = Scanner::new(Kind::Binary, limits);
    scanner.push(b"levels/props/a.ytd\0levels/props/b.ytd\0levels/props/a.ytd\0");
    scanner.finish();
    let texts: Vec<String> = scanner.drain().into_iter().map(|c| c.text).collect();
    assert!(texts.contains(&"levels/props/a.ytd".to_string()));
    assert!(texts.contains(&"levels/props/b.ytd".to_string()));
}

#[test]
fn toml_is_parsed_as_a_document() {
    let document = b"[section]\nname = \"levels/props/a.ytd\"\nhash = \"0x0123456789ABCDEF\"\n";
    let extracted = extract(Kind::Toml, document, limits());
    assert!(extracted.parsed);
    assert!(has(&extracted, "levels/props/a.ytd"));
    assert!(has(&extracted, "section"));
    assert!(
        extracted
            .hashes
            .iter()
            .any(|hash| hash.method == "hex_literal")
    );
}

#[test]
fn yaml_values_are_parsed_as_documents() {
    let document = b"textures:\n  - levels/props/a.ytd\n  - levels/props/b.ytd\n";
    let extracted = extract(Kind::Yaml, document, limits());
    assert!(extracted.parsed);
    assert!(has(&extracted, "levels/props/a.ytd"));
    assert!(has(&extracted, "textures"));
}

#[test]
fn malformed_toml_records_a_warning_and_falls_back_to_a_scan() {
    let document = b"[section\nname = \"levels/props/a.ytd\"\n";
    let extracted = extract(Kind::Toml, document, limits());
    assert!(!extracted.parsed);
    assert!(!extracted.warnings.is_empty());
    assert!(has(&extracted, "levels/props/a.ytd"));
}

#[test]
fn binary_fragments_are_counted_not_stored() {
    // Four byte ASCII runs are what a decoded resource yields; none is a name.
    let document = b"\x01Ab3F\x02x9Qz\x03McKD\x04";
    let extracted = extract(Kind::Binary, document, limits());
    assert!(extracted.candidates.is_empty());
    assert!(extracted.rejected >= 3);
}

#[test]
fn identifier_and_path_shapes_are_kept() {
    for text in [
        "gameplay@traversal@generic@jump@vault",
        "prop_tree_01",
        "levels/americas/props/a.rpf",
        "prop_café.rpf",
    ] {
        assert!(candidate_shape(text), "{text}");
    }
    for text in [
        "Ab3F", "McKD", "x9Qz", "a", "props", "PWJ@F", "3Ki41B", "醫䌀",
    ] {
        assert!(!candidate_shape(text), "{text}");
    }
}

#[test]
fn a_document_keeps_its_short_field_names() {
    let document = b"<item path=\"levels/a.rpf\"/>";
    let extracted = extract(Kind::Xml, document, limits());
    assert!(has(&extracted, "item"));
    assert!(has(&extracted, "path"));
    assert!(has(&extracted, "levels/a.rpf"));
}

#[test]
fn utf8_non_ascii_text_is_kept_when_it_looks_like_a_path() {
    let document = "prop_café.rpf".as_bytes();
    let extracted = extract(Kind::Text(Encoding::Utf8), document, limits());
    assert!(has(&extracted, "prop_café.rpf"));
}

fn scan_chunks(kind: Kind, bytes: &[u8], chunk: usize) -> (Vec<String>, u64, u64, u64) {
    let mut scanner = Scanner::new(kind, limits());
    let mut texts = Vec::new();
    for part in bytes.chunks(chunk) {
        scanner.push(part);
        texts.extend(scanner.drain().into_iter().map(|candidate| candidate.text));
    }
    scanner.finish();
    texts.extend(scanner.drain().into_iter().map(|candidate| candidate.text));
    (
        texts,
        scanner.oversize(),
        scanner.rejected(),
        scanner.excluded_short(),
    )
}

#[test]
fn utf16_bmp_name_table_matches_the_character_policy() {
    let table = bmp_name_table();
    for unit in 0..=0xFFFFu32 {
        let expected = char::from_u32(unit).is_some_and(is_name_char);
        let actual = table[(unit >> 6) as usize] & (1u64 << (unit & 63)) != 0;
        assert_eq!(actual, expected, "U+{unit:04X}");
    }
}

#[test]
fn utf16_non_ascii_surrogates_and_odd_tails_are_chunk_invariant() {
    let text = "levels/wide/café_日本語.rpf";
    let supplementary = "levels/𐐀/a.rpf";
    for (encoding, big_endian) in [(Encoding::Utf16Le, false), (Encoding::Utf16Be, true)] {
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0);
        units.extend(supplementary.encode_utf16());
        units.push(0);
        units.extend([0xD800, 0x0041, 0xDC00]);
        units.push(0);
        units.extend("levels/after_surrogates.rpf".encode_utf16());
        units.push(0);
        let mut bytes = Vec::with_capacity(units.len() * 2 + 1);
        for unit in units {
            bytes.extend_from_slice(&if big_endian {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            });
        }
        bytes.push(0xFF);
        let kind = Kind::Text(encoding);
        let expected = scan_chunks(kind, &bytes, bytes.len());
        assert!(
            expected.0.iter().any(|candidate| candidate == text),
            "{encoding:?}: {expected:?}"
        );
        assert!(
            expected
                .0
                .iter()
                .any(|candidate| candidate == supplementary),
            "{encoding:?}: {expected:?}"
        );
        assert!(
            expected
                .0
                .iter()
                .any(|candidate| candidate == "levels/after_surrogates.rpf"),
            "{encoding:?}: {expected:?}"
        );
        for chunk in [1, 2, 3, 5, 7, bytes.len() - 1] {
            assert_eq!(scan_chunks(kind, &bytes, chunk), expected, "chunk {chunk}");
        }
    }
}

#[test]
fn narrow_non_ascii_and_invalid_bytes_are_chunk_invariant() {
    let bytes =
        b"levels/caf\xc3\xa9/a.rpf\x00bad\xff\x01levels/b.rpf\x00\xf0\x9f\x98\x80levels/c.rpf\x00";
    let expected = scan_chunks(Kind::Binary, bytes, bytes.len());
    assert!(
        expected
            .0
            .iter()
            .any(|candidate| candidate == "levels/café/a.rpf"),
        "{expected:?}"
    );
    assert!(
        expected
            .0
            .iter()
            .any(|candidate| candidate == "levels/b.rpf"),
        "{expected:?}"
    );
    for chunk in [1, 2, 3, 4, 5, 7, bytes.len() - 1] {
        assert_eq!(
            scan_chunks(Kind::Binary, bytes, chunk),
            expected,
            "chunk {chunk}"
        );
    }
}

#[test]
fn utf16_decoded_run_over_the_memory_bound_is_counted_once() {
    let bytes: Vec<u8> = "levels/café/日本語.rpf"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut limits = limits();
    limits.max_run_bytes = 8;
    let mut scanner = Scanner::new(Kind::Text(Encoding::Utf16Le), limits);
    scanner.push(&bytes);
    scanner.finish();
    assert!(scanner.drain().is_empty());
    assert_eq!(scanner.oversize(), 1);
}
