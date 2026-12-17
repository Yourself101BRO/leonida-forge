//! Generates the shared built-in name table artifact from the sharded text
//! sources.
//!
//! The shards under `data/<algorithm>/` are the source of truth: three logical
//! tables, sixteen text shards each. This script validates every shard, encodes
//! one LUTBIN v2 artifact, wraps its exact bytes in the distribution container
//! and writes the container to `OUT_DIR`. Executables do not embed it; the
//! release tooling stages the same file beside them. The build fails when a
//! shard is missing, misplaced or invalid, so a checkout cannot build a table
//! that differs from the canonical text.

use std::path::PathBuf;

#[path = "src/rpf/names/builtin_artifact.rs"]
mod builtin_artifact;
#[allow(dead_code)]
#[path = "src/rpf/names/builtin_format.rs"]
mod builtin_format;
#[path = "src/rpf/names/context.rs"]
mod context;
#[path = "src/rpf/names/keys.rs"]
mod keys;
#[path = "src/rpf/names/lines.rs"]
mod lines;
#[allow(dead_code)]
#[path = "src/rpf/names/lut.rs"]
mod lut;
#[allow(dead_code)]
#[path = "src/rpf/names/table.rs"]
mod table;
#[path = "src/rpf/names/uses.rs"]
mod uses;
#[path = "src/rpf/names/verify.rs"]
mod verify;

pub use keys::{Class, Key, fold, hash64, joaat};
pub use uses::Use;

/// `schema/hash.rs` reaches the hash functions through this path.
pub mod rpf {
    pub mod names {
        pub use crate::context::{ContextKind, NameContext};
        pub use crate::keys::*;
        pub use crate::uses::Use;
    }
}

/// The parser and the format reach the metadata hash through this path.
#[path = "src/schema/hash.rs"]
mod schema_hash;

pub mod schema {
    pub use crate::schema_hash::*;
}

/// The sources whose change invalidates the artifact.
const SOURCES: [&str; 10] = [
    "src/rpf/names/context.rs",
    "src/rpf/names/keys.rs",
    "src/rpf/names/uses.rs",
    "src/rpf/names/lines.rs",
    "src/rpf/names/table.rs",
    "src/rpf/names/verify.rs",
    "src/rpf/names/lut.rs",
    "src/rpf/names/builtin_artifact.rs",
    "src/rpf/names/builtin_format.rs",
    "src/schema/hash.rs",
];

fn main() {
    let manifest =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set"));

    for source in SOURCES {
        println!("cargo:rerun-if-changed={source}");
    }
    let data = manifest.join("data");
    for class in Class::ALL {
        let dir = class.data_dir();
        println!("cargo:rerun-if-changed=data/{dir}");
        for index in 0..builtin_artifact::SHARD_COUNT {
            println!(
                "cargo:rerun-if-changed=data/{dir}/{}",
                builtin_artifact::shard_file(index)
            );
        }
    }

    let bytes = builtin_artifact::generate(&data)
        .unwrap_or_else(|err| panic!("the built-in name table cannot be generated: {err}"));
    let path = out.join(builtin_artifact::FILE_NAME);
    std::fs::write(&path, &bytes)
        .unwrap_or_else(|err| panic!("cannot write {}: {err}", path.display()));
}
