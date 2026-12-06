//! `lforge debug archive`: the retained diagnostics read their entries from
//! the native table of contents. All fixtures are synthetic.

mod common;

use std::path::Path;

use common::{assemble, chunk_value, lforge, spec, stderr, write_archive, zlib_chunk};
use serde_json::Value;

/// A resource row with one system and one graphics page. The payload starts at
/// the first payload offset `assemble` uses.
fn native_resource(dir: &Path) -> (std::path::PathBuf, u64) {
    let mut system = vec![0u8; 0x400];
    system[8..16].copy_from_slice(&0x5000_00C0u64.to_le_bytes());
    system[0xC0 + 8] = 1;
    system[0xC0 + 9] = 1;
    let graphics = vec![0x42u8; 0x1000];
    let (system_region, system_chunk) = zlib_chunk(&system);
    let (graphics_region, graphics_chunk) = zlib_chunk(&graphics);
    let mut payload = system_region;
    payload.extend_from_slice(&graphics_region);
    let mut row = spec(&payload);
    row.chunks = Some(chunk_value(2, 4, &[system_chunk, graphics_chunk]));
    row.logical = Some((system.len() + graphics.len()) as u64);
    let bytes = assemble(&[row], &[]);
    (write_archive(dir, "resource.rpf", &bytes), 0x1000)
}

fn json(output: &std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn the_retained_diagnostics_are_registered() {
    let help = String::from_utf8(lforge(&["debug", "archive", "--help"]).stdout).unwrap();
    for command in [
        "resource", "probe", "inspect", "census", "registry", "verify",
    ] {
        assert!(
            help.contains(&format!("\n  {command} ")),
            "the diagnostic group does not list {command}: {help}"
        );
    }
    for command in ["scan", "metadata"] {
        assert!(
            !help.contains(&format!("\n  {command} ")),
            "the diagnostic group still lists {command}: {help}"
        );
    }

    let debug = String::from_utf8(lforge(&["debug", "--help"]).stdout).unwrap();
    for command in ["archive", "names"] {
        assert!(
            debug.contains(&format!("\n  {command} ")),
            "the diagnostic group does not list {command}: {debug}"
        );
    }
}

#[test]
fn the_removed_debug_commands_are_rejected() {
    for args in [
        &["debug", "archive", "scan", "x"][..],
        &["debug", "archive", "metadata", "x"],
        &["archive", "metadata", "x"],
    ] {
        let output = lforge(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn the_debug_inspector_keeps_no_public_inspection_switches() {
    for args in [
        &["debug", "archive", "inspect", "x", "--row", "0", "--raw"][..],
        &[
            "debug", "archive", "inspect", "x", "--row", "0", "--sample", "4",
        ],
        &["debug", "archive", "inspect", "x", "--row", "0", "--blocks"],
        &["debug", "archive", "inspect", "x", "--row", "0", "--verify"],
    ] {
        let output = lforge(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("unexpected argument"),
            "{args:?}: {}",
            stderr(&output)
        );
    }

    let help = String::from_utf8(lforge(&["archive", "inspect", "--help"]).stdout).unwrap();
    for option in ["--raw", "--sample", "--blocks", "--verify"] {
        assert!(
            help.contains(option),
            "the public inspector lost {option}: {help}"
        );
    }
}

#[test]
fn a_resource_is_read_from_its_native_row() {
    let temp = tempfile::tempdir().unwrap();
    let (path, payload) = native_resource(temp.path());
    let id = format!("0x{payload:X}");
    let report = json(&lforge(&[
        "debug",
        "archive",
        "resource",
        path.to_str().unwrap(),
        &id,
        "--json",
    ]));
    assert_eq!(report["row"], 0);
    assert_eq!(report["offset"], payload);
    assert_eq!(report["status"], "complete");
    assert_eq!(report["system_size"], 0x400);
    assert_eq!(report["graphics_size"], 0x1000);
    assert_eq!(report["page_map"]["offset"], 0xC0);
    assert_eq!(report["page_map"]["system_pages"], 1);
    assert_eq!(report["page_map"]["graphics_pages"], 1);
    assert_eq!(report["encoding"], 4);
    let pages = report["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0]["segment"], "system");
    assert_eq!(pages[0]["size"], 0x400);
    assert_eq!(pages[1]["segment"], "graphics");
    assert_eq!(pages[1]["size"], 0x1000);

    // A chunk offset selects the row that stores the chunk.
    let second = format!("0x{:X}", pages[1]["offset"].as_u64().unwrap());
    let by_chunk = json(&lforge(&[
        "debug",
        "archive",
        "resource",
        path.to_str().unwrap(),
        &second,
        "--json",
    ]));
    assert_eq!(by_chunk, report);

    let by_row = json(&lforge(&[
        "debug",
        "archive",
        "resource",
        path.to_str().unwrap(),
        "--row",
        "0",
        "--json",
    ]));
    assert_eq!(by_row, report);

    let text = lforge(&["debug", "archive", "resource", path.to_str().unwrap(), &id]);
    assert!(text.status.success(), "{}", stderr(&text));
    let stdout = String::from_utf8(text.stdout).unwrap();
    assert!(stdout.contains("status:      complete"), "{stdout}");
    assert!(stdout.contains("graphics"), "{stdout}");
}

#[test]
fn a_row_without_a_chunk_table_is_not_a_resource() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_archive(
        temp.path(),
        "plain.rpf",
        &assemble(&[spec(b"stored as it is")], &[]),
    );
    let output = lforge(&[
        "debug",
        "archive",
        "resource",
        path.to_str().unwrap(),
        "0x1000",
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("has no chunk table"));
}

#[test]
fn a_resource_without_the_drawable_chain_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let (path, payload) = native_resource(temp.path());
    let id = format!("0x{payload:X}");
    let output = lforge(&[
        "debug",
        "archive",
        "resource",
        path.to_str().unwrap(),
        &id,
        "--drawable",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("does not have the drawable chain shape"));
}

#[test]
fn a_dictionary_read_uses_the_decoded_segments() {
    let temp = tempfile::tempdir().unwrap();
    let (path, payload) = native_resource(temp.path());
    let id = format!("0x{payload:X}");
    let report = json(&lforge(&[
        "debug",
        "archive",
        "resource",
        path.to_str().unwrap(),
        &id,
        "--dictionary",
        "--json",
    ]));
    assert_eq!(report["status"], "complete");
    assert!(report["dictionary"].is_object(), "{report}");
}
