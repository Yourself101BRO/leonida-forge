//! Compiles the C boundary against an externally built decoder install tree.
//!
//! `LFORGE_BINK2_ROOT` must point at a prefix holding `include/` (decoder
//! headers) and `lib/` (import libraries); the matching DLLs are copied next to
//! the executables at packaging time. Without the variable the crate compiles a
//! backend that reports the decoder as unavailable, so workspace builds on
//! machines and targets without the library stay green.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=LFORGE_BINK2_ROOT");
    println!("cargo:rerun-if-changed=src/shim.c");
    println!("cargo:rerun-if-changed=src/shim.h");
    println!("cargo::rustc-check-cfg=cfg(lforge_bink2_stub)");

    let root = env::var_os("LFORGE_BINK2_ROOT").map(PathBuf::from);
    let Some(root) = root else {
        println!("cargo:rustc-cfg=lforge_bink2_stub");
        return;
    };

    let include = root.join("include");
    let lib = root.join("lib");
    for (name, path) in [("include", &include), ("lib", &lib)] {
        assert!(
            path.is_dir(),
            "LFORGE_BINK2_ROOT has no {name} directory: {}",
            path.display()
        );
    }

    cc::Build::new()
        .file("src/shim.c")
        .include(&include)
        .warnings(true)
        .compile("lforge_bink2_shim");

    println!("cargo:rustc-link-search=native={}", lib.display());
    for name in ["avcodec", "avfilter", "avutil"] {
        println!("cargo:rustc-link-lib={name}");
    }
}
