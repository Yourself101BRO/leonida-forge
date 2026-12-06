//! Generates the built-in name table from the canonical LUT files.
//!
//! The LUT text is the source of truth. This script parses it with the same
//! modules the application uses, checks that the artifact reproduces the
//! merged table exactly, and writes the result to `OUT_DIR`. It does not
//! change the LUT files, and the artifact is never committed.

use std::path::PathBuf;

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
const SOURCES: [&str; 9] = [
    "src/rpf/names/context.rs",
    "src/rpf/names/keys.rs",
    "src/rpf/names/uses.rs",
    "src/rpf/names/lines.rs",
    "src/rpf/names/table.rs",
    "src/rpf/names/verify.rs",
    "src/rpf/names/lut.rs",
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
    for class in Class::ALL {
        println!("cargo:rerun-if-changed=data/{}", class.lut_file());
    }

    let mut parsed = Vec::with_capacity(Class::ALL.len());
    for class in Class::ALL {
        let file = class.lut_file();
        let path = manifest.join("data").join(file);
        let lut = lut::Lut::read(&path)
            .unwrap_or_else(|err| panic!("cannot read bundled LUT {}: {err}", path.display()));
        assert_eq!(
            lut.namespace(),
            class,
            "bundled LUT {} declares the {} namespace",
            path.display(),
            lut.namespace().namespace()
        );
        parsed.push((class, lut));
    }
    let sources: Vec<(Class, &lut::Lut)> =
        parsed.iter().map(|(class, lut)| (*class, lut)).collect();
    let bytes = builtin_format::encode(&sources);
    let path = out.join("builtin.lutbin");
    std::fs::write(&path, &bytes)
        .unwrap_or_else(|err| panic!("cannot write {}: {err}", path.display()));
}
