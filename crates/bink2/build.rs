//! Compiles the C boundary against a decoder install tree built from pinned
//! upstream source.
//!
//! The tree holds `include/` (decoder headers), `lib/` (import libraries) and
//! `bin/` (the DLLs the executables load). `LFORGE_BINK2_ROOT` names it. When
//! no complete tree is found and the `third-party/bink2-src` submodule is
//! checked out, this script runs `scripts/build-bink2-win64.ps1` to produce one,
//! so `cargo build` and `cargo run` need no preparation beforehand. Without that
//! source the crate compiles a backend that reports the decoder as unavailable,
//! which keeps builds on machines and targets without the library green.
//! `LFORGE_BINK2_AUTOBUILD=0` forbids the script run.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Where the decoder build script stages its output by default.
const STAGED_PREFIX: &str = "third-party/bink2-win64";
/// Upstream checkout the script compiles; the script itself checks the commit.
const PINNED_SOURCE: &str = "third-party/bink2-src";
/// Install-tree contents the crate links against, by library name.
const LIBRARIES: [&str; 3] = ["avcodec", "avfilter", "avutil"];

fn main() {
    println!("cargo:rerun-if-env-changed=LFORGE_BINK2_ROOT");
    println!("cargo:rerun-if-env-changed=LFORGE_BINK2_AUTOBUILD");
    println!("cargo:rerun-if-changed=src/shim.c");
    println!("cargo:rerun-if-changed=src/shim.h");
    println!("cargo::rustc-check-cfg=cfg(lforge_bink2_stub)");

    let workspace = workspace_root();
    let prefix = env::var_os("LFORGE_BINK2_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.join(STAGED_PREFIX));

    if !is_staged(&prefix) {
        // A half-written tree is never intentional, and linking it would fail
        // with the linker's diagnostic instead of this one.
        assert!(
            !prefix.exists(),
            "{} exists but holds no complete decoder install tree; delete it and build again",
            prefix.display()
        );

        if !target_is_windows() || !autobuild_enabled() {
            println!("cargo:rustc-cfg=lforge_bink2_stub");
            return;
        }

        let source = workspace.join(PINNED_SOURCE);
        if !source.is_dir() {
            println!(
                "cargo:warning=the decoder source is not checked out, so the metadata-only backend is used; run `git submodule update --init {PINNED_SOURCE}` to link the decoder"
            );
            println!("cargo:rustc-cfg=lforge_bink2_stub");
            return;
        }

        build_decoder(&workspace, &source, &prefix);
    }

    compile(&prefix);
    copy_libraries(&prefix.join("bin"));
}

/// The build script sits in `crates/bink2`, two directories below the root that
/// holds `scripts/` and `third-party/`.
fn workspace_root() -> PathBuf {
    let manifest =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .expect("crates/bink2 is two levels below the workspace root")
        .to_path_buf()
}

fn autobuild_enabled() -> bool {
    env::var("LFORGE_BINK2_AUTOBUILD").map_or(true, |value| value != "0")
}

fn target_is_windows() -> bool {
    matches!(env::var("CARGO_CFG_TARGET_OS").as_deref(), Ok("windows"))
}

/// A usable tree carries the headers, the import library for every linked
/// library and at least one DLL, so a half-finished build is not mistaken for a
/// staged one.
fn is_staged(prefix: &Path) -> bool {
    if !prefix.join("include").is_dir() {
        return false;
    }
    LIBRARIES
        .iter()
        .all(|name| prefix.join("lib").join(format!("{name}.lib")).is_file())
        && has_library_dll(&prefix.join("bin"))
}

fn has_library_dll(bin: &Path) -> bool {
    fs::read_dir(bin).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| library_of(&entry.path()).is_some())
    })
}

/// The script needs a POSIX shell, the MinGW toolchain, make and Visual Studio's
/// `lib.exe` on PATH; it prints what is missing. Its output stays visible, since
/// the first build takes minutes.
fn build_decoder(workspace: &Path, source: &Path, prefix: &Path) {
    println!(
        "cargo:warning=building the Bink decoder from {} into {} (this takes a few minutes)",
        source.display(),
        prefix.display()
    );
    let status = run_build(workspace, source, prefix, "pwsh")
        .or_else(|error| match error.kind() {
            io::ErrorKind::NotFound => run_build(workspace, source, prefix, "powershell"),
            _ => Err(error),
        })
        .unwrap_or_else(|error| panic!("could not start the decoder build: {error}"));
    assert!(status.success(), "the decoder build failed with {status}");
    assert!(
        is_staged(prefix),
        "the decoder build finished but {} is still incomplete",
        prefix.display()
    );
}

fn run_build(
    workspace: &Path,
    source: &Path,
    prefix: &Path,
    shell: &str,
) -> io::Result<ExitStatus> {
    Command::new(shell)
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(workspace.join("scripts").join("build-bink2-win64.ps1"))
        .arg("-Source")
        .arg(source)
        .arg("-OutputRoot")
        .arg(prefix)
        .current_dir(workspace)
        .status()
}

fn compile(prefix: &Path) {
    let include = prefix.join("include");
    let lib = prefix.join("lib");

    cc::Build::new()
        .file("src/shim.c")
        .include(&include)
        .warnings(true)
        .compile("lforge_bink2_shim");

    println!("cargo:rustc-link-search=native={}", lib.display());
    for name in LIBRARIES {
        println!("cargo:rustc-link-lib={name}");
    }
}

/// The decoder is linked through import libraries, so the DLLs must be
/// resolvable when an executable starts. Cargo puts run and test binaries under
/// the profile directory, which is where the loader looks first.
fn copy_libraries(bin: &Path) {
    let Ok(entries) = fs::read_dir(bin) else {
        return;
    };
    let dlls: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| library_of(path).is_some())
        .collect();

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let profile = out_dir
        .ancestors()
        .nth(3)
        .expect("OUT_DIR is <profile>/build/<package>/out")
        .to_path_buf();
    let mut destinations = Vec::new();
    for directory in [
        profile.clone(),
        profile.join("deps"),
        profile.join("examples"),
    ] {
        if directory.is_dir() {
            destinations.push(directory);
        }
    }

    for destination in destinations {
        for dll in &dlls {
            let name = dll.file_name().expect("a decoder library has a name");
            let copy_to = destination.join(name);
            let current = fs::metadata(&copy_to).map(|meta| meta.len()).ok();
            let newest = fs::metadata(dll).map(|meta| meta.len()).ok();
            if current.is_some() && current == newest {
                continue;
            }
            if let Err(error) = fs::copy(dll, &copy_to) {
                println!(
                    "cargo:warning=could not place {} beside the executables: {error}",
                    copy_to.display()
                );
            }
        }
    }
}

/// Returns the library a decoder DLL belongs to, so unrelated files in the
/// directory are ignored. The staged names look like `avcodec-63.dll`.
fn library_of(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let (library, rest) = name.split_once('-')?;
    if !rest.to_ascii_lowercase().ends_with(".dll") {
        return None;
    }
    LIBRARIES
        .into_iter()
        .find(|candidate| library.eq_ignore_ascii_case(candidate))
}
