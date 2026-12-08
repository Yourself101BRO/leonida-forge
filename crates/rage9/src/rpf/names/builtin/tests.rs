use super::*;
use crate::rpf::names::{Key, joaat};

fn key32_lut(name: &str, declared: u32) -> String {
    format!("# leonida-forge-lut: 1\n# namespace: key32\n\n0x{declared:08X}\t{name}\n")
}

#[test]
fn the_embedded_tables_parse_and_cover_every_namespace() {
    let builtin = Builtin::load(None);
    assert_eq!(builtin.sources().len(), FILES.len());
    assert!(
        builtin.problems().next().is_none(),
        "{:?}",
        builtin.sources()
    );
    for source in builtin.sources() {
        assert!(source.path.is_none(), "{source:?}");
        assert!(source.entries > 0, "{source:?}");
    }
    assert!(builtin.sources().iter().all(|source| source.added > 0));
    let keys: Vec<&Key> = builtin
        .table()
        .entries()
        .iter()
        .filter_map(|entry| entry.declared.as_ref())
        .collect();
    for class in Class::ALL {
        assert!(
            keys.iter().any(|key| key.class() == class),
            "no {class:?} record"
        );
    }
}

#[test]
fn a_lut_beside_the_executable_is_merged_after_the_embedded_ones() {
    let directory = tempfile::tempdir().unwrap();
    let file = Class::Key32.lut_file();
    let readme = joaat(b"synthetic/readme-7f3a.txt");
    std::fs::write(
        directory.path().join(file),
        key32_lut("synthetic/readme-7f3a.txt", readme),
    )
    .unwrap();
    let builtin = Builtin::load(Some(directory.path()));
    assert_eq!(builtin.sources().len(), FILES.len() + 1);
    let added = builtin.sources().last().unwrap();
    assert!(added.problem.is_none(), "{added:?}");
    assert_eq!(added.file, file);
    assert_eq!(
        added.path.as_deref(),
        Some(directory.path().join(file).as_path())
    );
    assert_eq!(added.entries, 1);
    assert_eq!(added.added, 1);
    assert!(
        builtin
            .table()
            .entries()
            .iter()
            .any(|entry| entry.name == "synthetic/readme-7f3a.txt")
    );
}

#[test]
fn an_unusable_lut_beside_the_executable_is_reported_and_skipped() {
    let directory = tempfile::tempdir().unwrap();
    let file = Class::Hash64.lut_file();
    std::fs::write(directory.path().join(file), "not a LUT\n").unwrap();
    let builtin = Builtin::load(Some(directory.path()));
    let problem = builtin.problems().next().expect("the file is reported");
    assert_eq!(problem.file, file);
    assert!(problem.problem.as_ref().unwrap().contains("line 1"));
    assert!(!builtin.is_empty());
}

#[test]
fn a_missing_directory_reads_only_the_embedded_tables() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing");
    assert_eq!(Builtin::load(Some(&missing)), Builtin::load(None));
}

/// The generated artifact must reproduce the table the canonical LUT text
/// produces, entry for entry, with the same order, uses, keys, verification
/// state and source statistics. It must also rebuild each parsed LUT exactly,
/// which is what `debug names audit` reports on.
#[test]
fn the_generated_table_matches_the_canonical_luts() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
    let mut merged = StringTable::default();
    let mut parsed = Vec::new();
    for class in Class::ALL {
        let lut = Lut::read(&root.join(class.lut_file())).expect("the canonical LUT reads");
        assert_eq!(lut.namespace(), class);
        merged.merge_lut(&lut);
        parsed.push((class, lut));
    }

    let builtin = Builtin::load(None);
    assert_eq!(builtin.table(), &merged, "entry order or contents differ");
    assert_eq!(
        builtin.indexed(),
        &IndexedTable::new(merged.clone()),
        "the declared-key index differs"
    );

    let mut reference = StringTable::default();
    assert_eq!(builtin.sources().len(), parsed.len());
    for (source, (class, lut)) in builtin.sources().iter().zip(&parsed) {
        assert_eq!(source.file, class.lut_file());
        assert_eq!(source.path, None);
        assert!(source.problem.is_none(), "{source:?}");
        assert_eq!(source.entries, lut.records());
        assert_eq!(source.verified, lut.verified());
        assert_eq!(source.added, reference.merge_lut(lut));
    }

    for (class, lut) in &parsed {
        let rebuilt = bundled(class.lut_file()).expect("the source rebuilds");
        assert_eq!(
            rebuilt.to_text(),
            lut.to_text(),
            "{} did not rebuild byte for byte",
            class.lut_file()
        );
        assert_eq!(rebuilt.duplicates(), lut.duplicates());
        assert_eq!(rebuilt.unresolved(), lut.unresolved());
        assert_eq!(rebuilt.entries(), lut.entries());
        assert_eq!(rebuilt.strings(), lut.strings());
    }

    let sources: Vec<(Class, &Lut)> = parsed.iter().map(|(class, lut)| (*class, lut)).collect();
    assert_eq!(
        builtin_format::encode(&sources),
        EMBEDDED,
        "the compiled artifact is not what the canonical LUTs generate"
    );
}
