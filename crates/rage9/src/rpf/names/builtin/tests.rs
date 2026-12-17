//! Tests for the built-in name table: the artifact installed beside the
//! executable, its absence, its refusal, and the text tables that merge after
//! it.

use super::*;
use crate::rpf::names::{Key, NameContext, Use, hash64, joaat};
use crate::schema::hash::identifier_hash;

/// The artifact the build script generated from the checked-in shards.
const INSTALLED: &str = concat!(env!("OUT_DIR"), "/builtin.lutbin.zst");

fn installed() -> PathBuf {
    PathBuf::from(INSTALLED)
}

fn key32_lut(name: &str, declared: u32) -> String {
    format!("# leonida-forge-lut: 8\n# namespace: key32\n\n0x{declared:08X}\t{name}\tfilename\n")
}

/// One record per namespace, ascending by key: `(value, text line)`.
fn records(class: Class) -> Vec<(u64, String)> {
    let mut records: Vec<(u64, String)> = match class {
        Class::Hash64 => ["synthetic/hash-alpha.bin"]
            .iter()
            .map(|name| {
                let value = hash64(name.as_bytes());
                (value, format!("0x{value:016X}\t{name}\ttext"))
            })
            .collect(),
        Class::Key32 => [("alpha", "filename"), ("beta", "text")]
            .iter()
            .map(|(name, uses)| {
                let value = joaat(name.as_bytes());
                (u64::from(value), format!("0x{value:08X}\t{name}\t{uses}"))
            })
            .collect(),
        Class::Metadata32 => [("owner_name", "structure:0x000000AB")]
            .iter()
            .map(|(name, context)| {
                let value = identifier_hash(name.as_bytes());
                (
                    u64::from(value),
                    format!("0x{value:08X}\t{name}\tidentifier\t{context}"),
                )
            })
            .collect(),
    };
    records.sort();
    records
}

/// A small shard tree in a temporary directory.
fn tiny_data() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for class in Class::ALL {
        let target = dir.path().join(class.data_dir());
        std::fs::create_dir_all(&target).unwrap();
        let header = format!(
            "# leonida-forge-lut: 8\n# namespace: {}\n\n",
            class.namespace()
        );
        let mut shards = vec![header; builtin_artifact::SHARD_COUNT];
        for (value, line) in records(class) {
            let shift = (class.width() - 1) * 4;
            let index = ((value >> shift) & 0xF) as usize;
            shards[index].push_str(&line);
            shards[index].push('\n');
        }
        for (index, text) in shards.iter().enumerate() {
            std::fs::write(target.join(builtin_artifact::shard_file(index)), text).unwrap();
        }
    }
    dir
}

/// A small artifact generated from [`tiny_data`] in its own directory.
fn tiny_artifact() -> (tempfile::TempDir, tempfile::TempDir) {
    let data = tiny_data();
    let holder = tempfile::tempdir().unwrap();
    let bytes = generate_artifact(data.path()).expect("the small table generates");
    std::fs::write(holder.path().join(builtin_artifact::FILE_NAME), &bytes).unwrap();
    (data, holder)
}

fn artifact_in(holder: &Path) -> PathBuf {
    holder.join(builtin_artifact::FILE_NAME)
}

#[test]
fn the_installed_artifact_is_the_builtin_table() {
    let builtin = Builtin::load_files(Some(&installed()), None);
    assert_eq!(
        builtin.artifact(),
        &ArtifactStatus::Loaded { path: installed() }
    );
    assert!(builtin.artifact().problem().is_none());
    assert_eq!(builtin.sources().len(), FILES.len());
    assert!(
        builtin.problems().next().is_none(),
        "{:?}",
        builtin.sources()
    );
    for (source, file) in builtin.sources().iter().zip(FILES) {
        assert_eq!(source.file, file);
        assert_eq!(source.path, None, "the built-in table has no text path");
        assert!(source.entries > 0, "{source:?}");
        assert!(source.added > 0, "{source:?}");
        assert!(source.verified > 0, "{source:?}");
    }
    assert!(!builtin.is_empty());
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

/// The generated artifact must reproduce the table the sharded text produces,
/// entry for entry, with the same order, uses, keys, verification state and
/// source statistics. It must also rebuild each parsed table exactly, which is
/// what `debug names audit` reports on.
#[test]
fn the_generated_table_matches_the_sharded_tables() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
    let mut merged = StringTable::default();
    let mut parsed = Vec::new();
    for class in Class::ALL {
        let lut = builtin_artifact::read_shards(&root, class).expect("the shards read");
        assert_eq!(lut.namespace(), class);
        merged.merge_lut(&lut);
        parsed.push((class, lut));
    }

    let builtin = Builtin::load_files(Some(&installed()), None);
    assert_eq!(builtin.table(), &merged, "entry order or contents differ");
    assert_eq!(
        builtin.indexed(),
        &IndexedTable::new(merged.clone()),
        "the declared-key index differs"
    );

    let mut reference = StringTable::default();
    assert_eq!(builtin.sources().len(), parsed.len());
    for (index, (source, (class, lut))) in builtin.sources().iter().zip(&parsed).enumerate() {
        assert_eq!(source.file, class.lut_file());
        assert_eq!(source.path, None);
        assert!(source.problem.is_none(), "{source:?}");
        assert_eq!(source.entries, lut.records());
        assert_eq!(source.verified, lut.verified());
        assert_eq!(source.added, reference.merge_lut(lut));

        let rebuilt =
            bundled_at(&installed(), class.lut_file(), index).expect("the source rebuilds");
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

    let container = std::fs::read(installed()).expect("the build output is in OUT_DIR");
    assert_eq!(
        generate_artifact(&root).expect("the shards generate the artifact again"),
        container,
        "the installed artifact is not what the shards generate"
    );
    let payload = unpack_artifact(&container).expect("the container holds the table");
    let sources: Vec<(Class, &Lut)> = parsed.iter().map(|(class, lut)| (*class, lut)).collect();
    assert_eq!(
        builtin_format::encode(&sources),
        payload,
        "the container payload is not the encoded table"
    );
}

#[test]
fn a_missing_artifact_leaves_the_builtin_table_empty() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join(builtin_artifact::FILE_NAME);
    let builtin = Builtin::load_files(Some(&missing), None);
    assert!(builtin.is_empty());
    assert!(
        builtin.sources().is_empty(),
        "no source is invented for a missing artifact"
    );
    assert_eq!(
        builtin.artifact(),
        &ArtifactStatus::Missing {
            path: Some(missing)
        }
    );
    assert!(
        builtin.artifact().problem().is_none(),
        "absence is a supported mode, not a fault"
    );

    let none = Builtin::load_files(None, None);
    assert_eq!(none, Builtin::default());
    assert!(none.is_empty());
    assert_eq!(none.artifact(), &ArtifactStatus::Missing { path: None });
}

#[test]
fn a_missing_artifact_still_reads_the_text_tables() {
    let directory = tempfile::tempdir().unwrap();
    let file = Class::Key32.lut_file();
    let name = "synthetic/readme-7f3a.txt";
    let readme = joaat(name.as_bytes());
    std::fs::write(directory.path().join(file), key32_lut(name, readme)).unwrap();
    let missing = directory.path().join(builtin_artifact::FILE_NAME);

    let builtin = Builtin::load_files(Some(&missing), Some(directory.path()));
    assert_eq!(builtin.sources().len(), 1);
    let source = &builtin.sources()[0];
    assert_eq!(source.file, file);
    assert!(source.problem.is_none(), "{source:?}");
    assert!(builtin.problems().next().is_none());
    assert!(
        builtin
            .table()
            .entries()
            .iter()
            .any(|entry| entry.name == name),
        "the text table supplies the only name"
    );
    assert!(matches!(builtin.artifact(), ArtifactStatus::Missing { .. }));
}

#[test]
fn an_invalid_artifact_is_refused_whole() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.zst");
    std::fs::write(&junk, b"not a built-in name table").unwrap();

    // Small damaged containers built from the fixture: truncated, a wrong
    // codec byte and a flipped compressed byte.
    let (data, holder) = tiny_artifact();
    let full = std::fs::read(artifact_in(holder.path())).unwrap();
    let truncated = dir.path().join("truncated.zst");
    std::fs::write(&truncated, &full[..full.len() - 7]).unwrap();
    let wrong_codec = dir.path().join("codec.zst");
    let mut bytes = full.clone();
    bytes[8] = 1;
    std::fs::write(&wrong_codec, &bytes).unwrap();
    let flipped = dir.path().join("flipped.zst");
    let mut bytes = full.clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x40;
    std::fs::write(&flipped, &bytes).unwrap();
    drop(data);

    for path in [&junk, &truncated, &wrong_codec, &flipped] {
        let builtin = Builtin::load_files(Some(path), None);
        assert!(builtin.is_empty(), "{}", path.display());
        assert!(
            builtin.sources().is_empty(),
            "{}: nothing of a refused artifact is a source",
            path.display()
        );
        let ArtifactStatus::Invalid {
            path: reported,
            reason,
        } = builtin.artifact()
        else {
            panic!("{} was not refused", path.display());
        };
        assert_eq!(reported, path);
        assert!(!reason.is_empty());
        let problem = builtin
            .artifact()
            .problem()
            .expect("a refused artifact is reported");
        assert!(problem.contains("not usable"), "{problem}");
        assert!(
            problem.contains(builtin_artifact::FILE_NAME),
            "the message names the file to replace: {problem}"
        );
    }
}

#[test]
fn an_invalid_artifact_still_reads_the_text_tables() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.zst");
    std::fs::write(&junk, b"not a built-in name table").unwrap();
    let tables = tempfile::tempdir().unwrap();
    let file = Class::Key32.lut_file();
    let name = "synthetic/override-9c1d.txt";
    let value = joaat(name.as_bytes());
    std::fs::write(tables.path().join(file), key32_lut(name, value)).unwrap();

    let builtin = Builtin::load_files(Some(&junk), Some(tables.path()));
    assert!(matches!(builtin.artifact(), ArtifactStatus::Invalid { .. }));
    assert_eq!(builtin.sources().len(), 1);
    assert!(builtin.sources()[0].problem.is_none());
    assert!(builtin.problems().next().is_none());
    assert!(
        builtin
            .table()
            .entries()
            .iter()
            .any(|entry| entry.name == name),
        "the text table supplies the name the artifact could not"
    );
}

#[test]
fn a_valid_artifact_merges_text_tables_after_it() {
    let (_data, holder) = tiny_artifact();
    let artifact = artifact_in(holder.path());
    let tables = tempfile::tempdir().unwrap();
    let file = Class::Key32.lut_file();
    let name = "synthetic/extra-55aa.txt";
    let value = joaat(name.as_bytes());
    std::fs::write(tables.path().join(file), key32_lut(name, value)).unwrap();

    let builtin = Builtin::load_files(Some(&artifact), Some(tables.path()));
    assert_eq!(
        builtin.artifact(),
        &ArtifactStatus::Loaded { path: artifact }
    );
    assert_eq!(builtin.sources().len(), FILES.len() + 1);
    let added = builtin.sources().last().unwrap();
    assert!(added.problem.is_none(), "{added:?}");
    assert_eq!(added.file, file);
    assert_eq!(
        added.path.as_deref(),
        Some(tables.path().join(file).as_path())
    );
    assert_eq!(added.entries, 1);
    assert_eq!(added.added, 1);
    for expected in ["alpha", name] {
        assert!(
            builtin
                .table()
                .entries()
                .iter()
                .any(|entry| entry.name == expected),
            "{expected} is missing"
        );
    }
}

#[test]
fn an_unusable_text_table_is_reported_and_skipped() {
    let (_data, holder) = tiny_artifact();
    let artifact = artifact_in(holder.path());
    let directory = tempfile::tempdir().unwrap();
    let file = Class::Hash64.lut_file();
    std::fs::write(directory.path().join(file), "not a LUT\n").unwrap();
    let builtin = Builtin::load_files(Some(&artifact), Some(directory.path()));
    let problem = builtin.problems().next().expect("the file is reported");
    assert_eq!(problem.file, file);
    assert!(problem.problem.as_ref().unwrap().contains("line 1"));
    assert!(!builtin.is_empty(), "the built-in table is still loaded");
}

#[test]
fn a_missing_directory_reads_only_the_builtin_table() {
    let (_data, holder) = tiny_artifact();
    let artifact = artifact_in(holder.path());
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing");
    assert_eq!(
        Builtin::load_files(Some(&artifact), Some(&missing)),
        Builtin::load_files(Some(&artifact), None)
    );
}

/// A version 8 table beside the executable is the runtime path a native export
/// takes. The scope of a name must survive the merge, and a key that only holds
/// an unresolved role must not become a name.
#[test]
fn a_version_eight_table_beside_the_executable_keeps_native_scopes() {
    let directory = tempfile::tempdir().unwrap();
    let file = Class::Metadata32.lut_file();
    let named = crate::schema::hash::identifier_hash(b"owner_name");
    let unresolved = 0x0012_3456u32;
    let table = format!(
        "# leonida-forge-lut: 8\n# namespace: metadata32\n\n\
         0x{named:08X}\towner_name\tidentifier\tstructure:0x000000AB\n\
         0x{unresolved:08X}\t\tidentifier\tstructure:0x000000AB\n"
    );
    std::fs::write(directory.path().join(file), table).unwrap();

    let builtin = Builtin::load_files(None, Some(directory.path()));
    let loaded = builtin.sources().last().expect("the file is read");
    assert!(loaded.problem.is_none(), "{loaded:?}");
    assert!(loaded.path.is_some());

    let context = NameContext::structure(0x0000_00AB);
    let key = Key::Metadata32(named);
    assert_eq!(
        builtin
            .table()
            .matching_use_in_context(key, Use::IDENTIFIER, Some(context))
            .count(),
        1,
        "the name is resolved inside its owner"
    );
    assert_eq!(
        builtin.table().matching_use(key, Use::IDENTIFIER).count(),
        0,
        "a scoped name is not a global name"
    );
    assert_eq!(
        builtin
            .table()
            .matching_use_in_context(key, Use::IDENTIFIER, None)
            .count(),
        0,
        "the global scope does not see an owner's name"
    );
    assert_eq!(
        builtin
            .table()
            .matching_use(Key::Metadata32(unresolved), Use::IDENTIFIER)
            .count(),
        0,
        "a key with no text never enters the name index"
    );
}

#[test]
fn bundled_reports_absence_and_refusal_differently() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join(builtin_artifact::FILE_NAME);
    let err = bundled_at(&missing, Class::Key32.lut_file(), 1).unwrap_err();
    assert!(err.contains("is not installed"), "{err}");
    assert!(err.contains("does not exist"), "{err}");

    let junk = directory.path().join("junk.zst");
    std::fs::write(&junk, b"not a built-in name table").unwrap();
    let err = bundled_at(&junk, Class::Key32.lut_file(), 1).unwrap_err();
    assert!(err.contains("is not usable"), "{err}");
    assert!(!err.contains("is not installed"), "{err}");

    let (_data, holder) = tiny_artifact();
    let artifact = artifact_in(holder.path());
    let lut = bundled_at(&artifact, Class::Key32.lut_file(), 1).expect("the table rebuilds");
    assert_eq!(lut.namespace(), Class::Key32);
    assert_eq!(lut.records(), records(Class::Key32).len());
}

#[test]
fn bundled_refuses_a_name_that_is_not_a_bundled_table() {
    let err = bundled("not-a-table.lut").unwrap_err();
    assert!(
        err.contains("no bundled table named not-a-table.lut"),
        "{err}"
    );
}

#[test]
fn the_shared_table_is_one_instance() {
    assert!(std::ptr::eq(Builtin::shared(), Builtin::shared()));
}
