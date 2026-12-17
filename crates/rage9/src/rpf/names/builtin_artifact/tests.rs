//! Tests for the sharded table sources and the distribution container.
//!
//! Fixtures are built in a temporary directory. The real tables are checked by
//! the tests in `builtin`.

use super::*;
use crate::rpf::names::{hash64, joaat};
use crate::schema::hash::identifier_hash;

/// The records of one namespace, ascending by key: `(value, text line)`.
fn records(class: Class) -> Vec<(u64, String)> {
    let mut records: Vec<(u64, String)> = match class {
        Class::Hash64 => ["synthetic/hash-alpha.bin", "synthetic/hash-beta.bin"]
            .iter()
            .map(|name| {
                let value = hash64(name.as_bytes());
                (value, format!("0x{value:016X}\t{name}\ttext"))
            })
            .collect(),
        Class::Key32 => [("alpha", "filename"), ("beta", "text"), ("gamma", "text")]
            .iter()
            .map(|(name, uses)| {
                let value = joaat(name.as_bytes());
                (u64::from(value), format!("0x{value:08X}\t{name}\t{uses}"))
            })
            .collect(),
        Class::Metadata32 => [
            ("owner_name", "structure:0x000000AB"),
            ("owner_mark", "enumeration:0x000000CD"),
        ]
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

fn shard_index(class: Class, value: u64) -> usize {
    ((value >> ((class.width() - 1) * 4)) & 0xF) as usize
}

fn write_class(root: &Path, class: Class, records: &[(u64, String)]) {
    let dir = root.join(class.data_dir());
    std::fs::create_dir_all(&dir).unwrap();
    let header = format!(
        "# leonida-forge-lut: 8\n# namespace: {}\n\n",
        class.namespace()
    );
    let mut shards = vec![header; SHARD_COUNT];
    for (value, line) in records {
        let shard = &mut shards[shard_index(class, *value)];
        shard.push_str(line);
        shard.push('\n');
    }
    for (index, text) in shards.iter().enumerate() {
        std::fs::write(dir.join(shard_file(index)), text).unwrap();
    }
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for class in Class::ALL {
        write_class(dir.path(), class, &records(class));
    }
    dir
}

fn shard_path(root: &Path, class: Class, index: usize) -> PathBuf {
    root.join(class.data_dir()).join(shard_file(index))
}

fn edit_shard(root: &Path, class: Class, index: usize, change: impl FnOnce(String) -> String) {
    let path = shard_path(root, class, index);
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, change(text)).unwrap();
}

/// A payload with enough variety that the compressed frame has real content.
fn payload() -> Vec<u8> {
    let mut bytes = Vec::with_capacity(64 * 1024);
    let mut state = 0x9E37_79B9u32;
    for _ in 0..16 * 1024 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes
}

#[test]
fn the_container_round_trips_exact_bytes() {
    let payload = payload();
    let container = pack(&payload).expect("the payload packs");
    assert_eq!(&container[..8], b"LFLUTPK1");
    assert_eq!(container[8], CODEC_ZSTD);
    assert_eq!(container[9], VERSION);
    assert_eq!(&container[10..12], &[0, 0]);
    assert_eq!(
        u64::from_le_bytes(container[12..20].try_into().unwrap()),
        payload.len() as u64
    );
    assert_eq!(
        u64::from_le_bytes(container[20..28].try_into().unwrap()),
        builtin_format::hash_bytes(&payload)
    );
    assert_eq!(
        u64::from_le_bytes(container[28..36].try_into().unwrap()),
        (container.len() - HEADER_LEN) as u64
    );
    assert_eq!(unpack(&container).expect("the container unpacks"), payload);
}

#[test]
fn the_container_is_deterministic() {
    let payload = payload();
    assert_eq!(pack(&payload).unwrap(), pack(&payload).unwrap());
}

#[test]
fn a_container_without_a_usable_table_is_not_packed() {
    assert!(pack(&[]).is_err(), "an empty table");
}

#[test]
fn a_damaged_container_is_refused() {
    let payload = payload();
    let base = pack(&payload).unwrap();
    let at = |index: usize, bytes: [u8; 8]| {
        let mut container = base.clone();
        container[index..index + 8].copy_from_slice(&bytes);
        container
    };
    let declared = payload.len() as u64;

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("short header", base[..HEADER_LEN - 1].to_vec()),
        ("bad magic", {
            let mut container = base.clone();
            container[0] ^= 1;
            container
        }),
        ("unknown codec", {
            let mut container = base.clone();
            container[8] = 1;
            container
        }),
        ("unknown version", {
            let mut container = base.clone();
            container[9] = VERSION + 1;
            container
        }),
        ("reserved low byte", {
            let mut container = base.clone();
            container[10] = 1;
            container
        }),
        ("reserved high byte", {
            let mut container = base.clone();
            container[11] = 1;
            container
        }),
        ("declared zero", at(12, 0u64.to_le_bytes())),
        (
            "declared past the limit",
            at(12, (DECODED_LIMIT + 1).to_le_bytes()),
        ),
        ("declared u64 max", at(12, u64::MAX.to_le_bytes())),
        ("declared one less", at(12, (declared - 1).to_le_bytes())),
        ("declared one more", at(12, (declared + 1).to_le_bytes())),
        ("wrong digest", {
            let mut container = base.clone();
            container[20] ^= 1;
            container
        }),
        (
            "compressed one less",
            at(28, (base.len() - HEADER_LEN - 1).to_le_bytes()),
        ),
        (
            "compressed one more",
            at(28, (base.len() - HEADER_LEN + 1).to_le_bytes()),
        ),
        ("truncated body", base[..base.len() - 1].to_vec()),
        ("trailing garbage", {
            let mut container = base.clone();
            container.push(0);
            container
        }),
        ("flipped last body byte", {
            let mut container = base.clone();
            let last = container.len() - 1;
            container[last] ^= 0xFF;
            container
        }),
        ("flipped middle body byte", {
            let mut container = base.clone();
            let middle = HEADER_LEN + (container.len() - HEADER_LEN) / 2;
            container[middle] ^= 0x10;
            container
        }),
        ("truncated frame inside a declared length", {
            let mut container = base.clone();
            let compressed = (container.len() - HEADER_LEN - 5) as u64;
            container[28..36].copy_from_slice(&compressed.to_le_bytes());
            container.truncate(container.len() - 5);
            container
        }),
    ];
    for (name, container) in cases {
        assert!(
            unpack(&container).is_err(),
            "{name}: a damaged container must be refused"
        );
    }
}

#[test]
fn a_valid_container_with_a_wrong_digest_is_refused() {
    let payload = payload();
    let mut container = pack(&payload).unwrap();
    container[20] ^= 0xFF;
    let err = unpack(&container).expect_err("the digest is checked");
    assert!(err.contains("digest"), "{err}");
}

#[test]
fn the_shard_digit_is_the_leading_hexadecimal_digit() {
    assert_eq!(shard_file(0), "0.lut");
    assert_eq!(shard_file(15), "f.lut");
    assert_eq!(shard_of(Class::Key32.key(0x0FFF_FFFF)), 0);
    assert_eq!(shard_of(Class::Key32.key(0x1000_0000)), 1);
    assert_eq!(shard_of(Class::Key32.key(0xFFFF_FFFF)), 15);
    assert_eq!(shard_of(Class::Metadata32.key(0x0000_0001)), 0);
    assert_eq!(shard_of(Class::Metadata32.key(0x7000_0000)), 7);
    assert_eq!(shard_of(Class::Hash64.key(0x0000_0000_0000_0001)), 0);
    assert_eq!(shard_of(Class::Hash64.key(0x1000_0000_0000_0000)), 1);
    assert_eq!(shard_of(Class::Hash64.key(0xF000_0000_0000_0000)), 15);
}

#[test]
fn the_fixture_shards_generate_the_table_they_hold() {
    let dir = fixture();
    let container = generate(dir.path()).expect("the fixture generates");
    assert_eq!(
        generate(dir.path()).unwrap(),
        container,
        "generation is deterministic"
    );
    let payload = unpack(&container).unwrap();

    let mut luts = Vec::new();
    for class in Class::ALL {
        let lut = read_shards(dir.path(), class).expect("the fixture shards read");
        assert_eq!(lut.namespace(), class);
        assert_eq!(lut.records(), records(class).len());
        luts.push((class, lut));
    }
    let sources: Vec<(Class, &Lut)> = luts.iter().map(|(class, lut)| (*class, lut)).collect();
    assert_eq!(builtin_format::encode(&sources), payload);

    let leaked: &'static [u8] = Box::leak(payload.into_boxed_slice());
    let decoded = builtin_format::decode_table(leaked).expect("the payload decodes");
    for class in Class::ALL {
        for (value, line) in records(class) {
            let name = line
                .split('\t')
                .nth(1)
                .expect("a fixture record has a name");
            let key = class.key(value);
            assert!(
                decoded
                    .table
                    .entries()
                    .iter()
                    .any(|entry| entry.declared == Some(key) && entry.name == name),
                "{} is missing from the decoded table",
                key.canonical()
            );
        }
    }
}

#[test]
fn a_missing_shard_directory_is_refused() {
    let dir = fixture();
    let class = Class::Key32;
    std::fs::remove_dir_all(dir.path().join(class.data_dir())).unwrap();
    let err = read_shards(dir.path(), class).expect_err("the directory is required");
    assert!(err.contains("shard directory"), "{err}");
}

#[test]
fn every_shard_file_is_required() {
    for index in [0usize, 3, 15] {
        let dir = fixture();
        let class = Class::Hash64;
        std::fs::remove_file(shard_path(dir.path(), class, index)).unwrap();
        let err = read_shards(dir.path(), class).expect_err("the shard is required");
        assert!(
            err.contains(&format!("shard {} is missing", shard_file(index))),
            "{err}"
        );
    }
}

#[test]
fn an_extra_file_in_the_shard_directory_is_refused() {
    let dir = fixture();
    let class = Class::Key32;
    let extra = dir.path().join(class.data_dir()).join("notes.txt");
    std::fs::write(&extra, "extra\n").unwrap();
    let err = read_shards(dir.path(), class).expect_err("only the shards are allowed");
    assert!(err.contains("notes.txt"), "{err}");
}

#[test]
fn a_non_file_entry_in_the_shard_directory_is_refused() {
    let dir = fixture();
    let class = Class::Key32;
    let extra = dir.path().join(class.data_dir()).join("subdir");
    std::fs::create_dir_all(&extra).unwrap();
    let err = read_shards(dir.path(), class).expect_err("only the shard files are allowed");
    assert!(err.contains("is not a file"), "{err}");
}

#[test]
fn a_key_in_the_wrong_shard_is_refused() {
    let dir = fixture();
    let class = Class::Key32;
    let (value, line) = records(class)
        .into_iter()
        .next()
        .expect("the fixture has a key32 record");
    let home = shard_index(class, value);
    let other = (home + 1) % SHARD_COUNT;
    edit_shard(dir.path(), class, home, |text| text.replace(&line, ""));
    edit_shard(dir.path(), class, other, |mut text| {
        text.push_str(&line);
        text.push('\n');
        text
    });
    let err = read_shards(dir.path(), class).expect_err("the shard digit decides the file");
    assert!(
        err.contains(&format!("belongs in {}", shard_file(home))),
        "{err}"
    );
}

#[test]
fn records_out_of_order_in_a_shard_are_refused() {
    let dir = fixture();
    let class = Class::Key32;
    let mut in_zero: Vec<(u32, String)> = (0u32..)
        .filter_map(|number| {
            let name = format!("shard-zero-{number}");
            let value = joaat(name.as_bytes());
            (shard_index(class, u64::from(value)) == 0)
                .then(|| (value, format!("0x{value:08X}\t{name}\ttext")))
        })
        .take(2)
        .collect();
    assert_eq!(in_zero.len(), 2);
    in_zero.sort();
    assert_ne!(in_zero[0].0, in_zero[1].0);
    in_zero.reverse();
    edit_shard(dir.path(), class, 0, |_| {
        let mut text = String::from("# leonida-forge-lut: 8\n# namespace: key32\n\n");
        for (_, line) in &in_zero {
            text.push_str(line);
            text.push('\n');
        }
        text
    });
    let err = read_shards(dir.path(), class).expect_err("a shard ascends by key");
    assert!(err.contains("ascending key order"), "{err}");
}

#[test]
fn a_shard_of_another_namespace_is_refused() {
    let dir = fixture();
    let dir_path = dir.path();
    let key32 = std::fs::read_to_string(shard_path(dir_path, Class::Key32, 0)).unwrap();
    std::fs::write(shard_path(dir_path, Class::Hash64, 0), key32).unwrap();
    let err = read_shards(dir_path, Class::Hash64).expect_err("the namespace is declared");
    assert!(err.contains("declares the key32 namespace"), "{err}");
}

#[test]
fn a_shard_that_is_not_version_eight_is_refused() {
    let dir = fixture();
    let class = Class::Key32;
    edit_shard(dir.path(), class, 0, |text| {
        text.replacen("# leonida-forge-lut: 8", "# leonida-forge-lut: 6", 1)
    });
    let err = read_shards(dir.path(), class).expect_err("the version is required");
    assert!(err.contains("declares LUT version 6"), "{err}");
}

#[test]
fn a_shard_without_a_version_declaration_is_refused() {
    let dir = fixture();
    let class = Class::Key32;
    edit_shard(dir.path(), class, 0, |text| {
        text.replacen("# leonida-forge-lut: 8\n", "", 1)
    });
    let err = read_shards(dir.path(), class).expect_err("the version is required");
    assert!(
        err.contains("does not begin with a LUT version declaration"),
        "{err}"
    );
}

#[test]
fn a_key_of_the_wrong_width_in_a_shard_is_refused() {
    let dir = fixture();
    let class = Class::Hash64;
    let (_, line) = records(class).into_iter().next().expect("a hash64 record");
    // Drop one leading hexadecimal digit so the key is narrower than hash64.
    let short = format!("0x{}", &line[3..]);
    assert_ne!(short.split('\t').next(), line.split('\t').next());
    edit_shard(dir.path(), class, 0, |text| {
        let header = text.split("0x").next().unwrap_or_default().to_string();
        format!("{header}{short}\n")
    });
    // The table parser refuses the width with its own message.
    let err = read_shards(dir.path(), class).expect_err("a hash64 key has sixteen digits");
    assert!(err.contains("16 hexadecimal digits"), "{err}");
}
