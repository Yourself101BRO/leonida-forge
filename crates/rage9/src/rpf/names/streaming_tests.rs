use std::io::{self, BufReader, Cursor, Read};

use super::{Key, Lut, StringTable, TableEntry, Use, hash64};

const FORMER_TABLE_BYTES: usize = 16 * 1024 * 1024;
const FORMER_LUT_BYTES: usize = 64 * 1024 * 1024;

#[test]
fn a_table_reads_exactly_the_former_byte_limit() {
    const TAIL: &[u8] = b"\nsentinel.rpf\n";
    let pad = FORMER_TABLE_BYTES - TAIL.len();
    let reader = io::repeat(b'#').take(pad as u64).chain(Cursor::new(TAIL));
    let table = StringTable::parse_reader(BufReader::with_capacity(7, reader)).unwrap();
    assert_eq!(table.skipped(), 0);
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].name, "sentinel.rpf");
}

#[test]
fn a_table_reads_past_the_former_byte_limit() {
    let reader = io::repeat(b'#')
        .take((FORMER_TABLE_BYTES + 1) as u64)
        .chain(Cursor::new(b"\nsentinel.rpf\n"));
    let table = StringTable::parse_reader(BufReader::with_capacity(7, reader)).unwrap();
    assert_eq!(table.skipped(), 0);
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].name, "sentinel.rpf");
}

#[test]
fn a_table_keeps_a_valid_line_above_the_former_line_limit() {
    let name = format!("path/{}.rpf", "x".repeat(5000));
    let table = StringTable::parse(format!("{name}\n").as_bytes());
    assert_eq!(table.entries().len(), 1);
    assert_eq!(table.entries()[0].name, name);
}

#[test]
fn a_table_handles_small_buffers_crlf_and_a_final_record() {
    let table = StringTable::parse_reader(BufReader::with_capacity(
        3,
        Cursor::new(b"# heading\r\nfirst.rpf\r\nsecond.rpf"),
    ))
    .unwrap();
    assert_eq!(table.entries().len(), 2);
    assert_eq!(table.entries()[0].name, "first.rpf");
    assert_eq!(table.entries()[1].name, "second.rpf");
}

#[test]
fn a_lut_reads_exactly_the_former_byte_limit() {
    let name = "levels/sentinel.rpf";
    let head = b"# leonida-forge-lut: 6\n# namespace: hash64\n";
    let tail = format!("\n0x{:016X}\t{name}\tfilename\n", hash64(name.as_bytes())).into_bytes();
    let pad = FORMER_LUT_BYTES - head.len() - tail.len();
    let reader = Cursor::new(head.to_vec())
        .chain(io::repeat(b'#').take(pad as u64))
        .chain(Cursor::new(tail));
    let lut = Lut::parse_reader(BufReader::with_capacity(11, reader)).unwrap();
    assert_eq!(lut.strings().len(), 1);
    assert_eq!(lut.strings()[0].text, name);
}

#[test]
fn a_lut_reads_past_the_former_byte_limit() {
    let name = "levels/sentinel.rpf";
    let tail = format!("\n0x{:016X}\t{name}\tfilename\n", hash64(name.as_bytes()));
    let reader = Cursor::new(b"# leonida-forge-lut: 6\n# namespace: hash64\n")
        .chain(io::repeat(b'#').take((FORMER_LUT_BYTES + 1) as u64))
        .chain(Cursor::new(tail.into_bytes()));
    let lut = Lut::parse_reader(BufReader::with_capacity(11, reader)).unwrap();
    assert_eq!(lut.strings().len(), 1);
    assert_eq!(lut.strings()[0].text, name);
}

#[test]
fn a_lut_keeps_a_record_above_the_former_line_limit() {
    let name = format!("levels/{}.rpf", "y".repeat(5000));
    let text = format!(
        "# leonida-forge-lut: 6\n# namespace: hash64\n0x{:016X}\t{name}\tfilename\n",
        hash64(name.as_bytes())
    );
    let lut = Lut::parse(text.as_bytes()).unwrap();
    assert_eq!(lut.strings().len(), 1);
    assert_eq!(lut.strings()[0].text, name);
}

#[test]
fn a_catalog_reads_past_the_former_byte_limit() {
    let name = "SentinelField";
    let tail = format!(
        "\n0x{:08X}\t{name}\texecutable\n",
        crate::schema::identifier_hash(name.as_bytes())
    );
    let reader = Cursor::new(b"# leonida-forge-schema-names: 1\n# domain: metadata32\n")
        .chain(io::repeat(b'#').take((FORMER_TABLE_BYTES + 1) as u64))
        .chain(Cursor::new(tail.into_bytes()));
    let catalog =
        crate::schema::Catalog::parse_reader(BufReader::with_capacity(5, reader)).unwrap();
    assert_eq!(
        catalog
            .lookup(crate::schema::identifier_hash(name.as_bytes()))
            .len(),
        1
    );
}

#[test]
fn a_catalog_keeps_a_record_above_the_former_line_limit() {
    let name = format!("Field{}", "z".repeat(5000));
    let text = format!(
        "# leonida-forge-schema-names: 1\n# domain: metadata32\n0x{:08X}\t{name}\texecutable\n",
        crate::schema::identifier_hash(name.as_bytes())
    );
    let catalog = crate::schema::Catalog::parse(text.as_bytes()).unwrap();
    assert_eq!(
        catalog
            .lookup(crate::schema::identifier_hash(name.as_bytes()))
            .len(),
        1
    );
}

#[test]
fn a_catalog_reads_exactly_the_former_byte_limit() {
    let name = "SentinelField";
    let head = b"# leonida-forge-schema-names: 1\n# domain: metadata32\n";
    let tail = format!(
        "\n0x{:08X}\t{name}\texecutable\n",
        crate::schema::identifier_hash(name.as_bytes())
    )
    .into_bytes();
    let pad = FORMER_TABLE_BYTES - head.len() - tail.len();
    let reader = Cursor::new(head.to_vec())
        .chain(io::repeat(b'#').take(pad as u64))
        .chain(Cursor::new(tail));
    let catalog =
        crate::schema::Catalog::parse_reader(BufReader::with_capacity(5, reader)).unwrap();
    assert_eq!(
        catalog
            .lookup(crate::schema::identifier_hash(name.as_bytes()))
            .len(),
        1
    );
}

#[test]
fn a_lut_handles_small_buffers_crlf_and_a_final_record() {
    let name = "levels/final.rpf";
    let text = format!(
        "# leonida-forge-lut: 6\r\n# namespace: hash64\r\n0x{:016X}\t{name}\tfilename",
        hash64(name.as_bytes())
    );
    let lut = Lut::parse_reader(BufReader::with_capacity(4, Cursor::new(text))).unwrap();
    assert_eq!(lut.strings().len(), 1);
    assert_eq!(lut.strings()[0].text, name);
}

#[test]
fn a_catalog_handles_small_buffers_crlf_and_a_final_record() {
    let name = "FinalField";
    let text = format!(
        "# leonida-forge-schema-names: 1\r\n# domain: metadata32\r\n0x{:08X}\t{name}\texecutable",
        crate::schema::identifier_hash(name.as_bytes())
    );
    let catalog =
        crate::schema::Catalog::parse_reader(BufReader::with_capacity(4, Cursor::new(text)))
            .unwrap();
    assert_eq!(
        catalog
            .lookup(crate::schema::identifier_hash(name.as_bytes()))
            .len(),
        1
    );
}

#[test]
fn a_lut_rejects_invalid_utf8_and_a_catalog_reports_it() {
    let lut = Lut::parse_reader(BufReader::new(Cursor::new(
        b"# leonida-forge-lut: 6\n# namespace: hash64\n0x0000000000000001\tbad\xFF\tfilename\n",
    )));
    assert!(lut.is_err());

    let catalog = crate::schema::Catalog::parse_reader(BufReader::new(Cursor::new(
        b"# leonida-forge-schema-names: 1\n# domain: metadata32\n0x00000001\tbad\xFF\texecutable\n",
    )));
    assert!(catalog.is_err());
}

#[test]
fn a_reader_error_after_a_valid_prefix_is_not_eof() {
    struct FailsAfter {
        data: Vec<u8>,
        sent: bool,
    }

    impl Read for FailsAfter {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if !self.data.is_empty() {
                let count = self.data.len().min(buffer.len());
                buffer[..count].copy_from_slice(&self.data[..count]);
                self.data.drain(..count);
                return Ok(count);
            }
            if !self.sent {
                self.sent = true;
                return Err(io::Error::other("injected read failure"));
            }
            Ok(0)
        }
    }

    let table = StringTable::parse_reader(BufReader::new(FailsAfter {
        data: b"good.rpf\npartial".to_vec(),
        sent: false,
    }));
    assert!(
        table.is_err(),
        "a table reader must not present a failed prefix as EOF"
    );

    let lut = Lut::parse_reader(BufReader::new(FailsAfter {
        data: b"# leonida-forge-lut: 6\n# namespace: hash64\n0x0000000000000001\tone\tfilename\npartial"
            .to_vec(),
        sent: false,
    }));
    assert!(
        lut.is_err(),
        "a LUT reader must not present a failed prefix as EOF"
    );

    let catalog = crate::schema::Catalog::parse_reader(BufReader::new(FailsAfter {
        data: b"# leonida-forge-schema-names: 1\n# domain: metadata32\n0x00000001\tOne\texecutable\npartial"
            .to_vec(),
        sent: false,
    }));
    assert!(
        catalog.is_err(),
        "a catalog reader must not present a failed prefix as EOF"
    );
}

#[test]
#[ignore = "stress: builds more than 4,194,304 entries"]
fn a_table_keeps_more_than_the_former_entry_limit() {
    const COUNT: usize = (4 << 20) + 1;
    let mut table = StringTable::default();
    for index in 0..COUNT {
        assert!(table.add(TableEntry {
            name: format!("entry/{index}").into(),
            uses: Use::FILENAME,
            declared: Some(Key::Key32(index as u32)),
            context: None,
        }));
    }
    assert_eq!(table.entries().len(), COUNT);
    assert_eq!(
        table.entries()[COUNT - 1].name,
        format!("entry/{}", COUNT - 1)
    );
}
