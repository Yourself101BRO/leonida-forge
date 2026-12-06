//! The public command hierarchy.
//!
//! These tests pin what the CLI exposes: the five public archive operations,
//! the diagnostic group, and the absence of the commands the redesign
//! removed.

use std::process::{Command, Output};

mod common;

fn lforge(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lforge"))
        .args(args)
        .output()
        .expect("failed to run lforge")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Collapses runs of spaces.
///
/// Help columns are aligned to the widest entry, so adding a command moves
/// every description sideways without changing any of its words.
fn collapsed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        if ch == ' ' {
            if !space {
                out.push(ch);
            }
            space = true;
        } else {
            out.push(ch);
            space = false;
        }
    }
    out
}

#[test]
fn info_json_is_valid_and_complete() {
    let output = lforge(&["info", "--json"]);
    assert!(output.status.success());

    let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["name"], "Leonida Forge");
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
    for key in ["os", "arch", "profile"] {
        assert!(info[key].as_str().is_some_and(|value| !value.is_empty()));
    }
}

#[test]
fn version_flag_prints_version() {
    let output = lforge(&["--version"]);
    assert!(output.status.success());
    assert_eq!(
        stdout(&output).trim(),
        format!("lforge {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn the_archive_group_exposes_exactly_the_public_operations() {
    let output = lforge(&["archive", "--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let help = stdout(&output);
    for command in ["info", "ls", "search", "inspect", "extract"] {
        assert!(
            help.contains(&format!("\n  {command} ")),
            "the archive group does not list {command}: {help}"
        );
    }
    // The executable belongs to the group, so every operation shows it.
    assert!(help.contains("--exe <PATH>"));
}

#[test]
fn every_archive_operation_documents_the_shared_executable() {
    for command in ["info", "ls", "search", "inspect", "extract"] {
        let output = lforge(&["archive", command, "--help"]);
        assert!(output.status.success(), "{command}: {}", stderr(&output));
        let help = stdout(&output);
        assert!(
            help.contains("--exe <PATH>"),
            "{command} does not document --exe: {help}"
        );
    }
}

#[test]
fn command_and_option_descriptions_read_in_one_voice() {
    // Every description starts lower case, clap's own help flag and help
    // subcommand included, so the interface reads as one list of labels.
    let root = stdout(&lforge(&["--help"]));
    let root_column = collapsed(&root);
    for line in [
        "\n  info     print application",
        "\n  archive  open, navigate",
        "\n  debug    diagnostic tools",
        "\n  help     print this message",
        "-h, --help     print help",
        "-V, --version  print version",
    ] {
        assert!(
            root_column.contains(&collapsed(line)),
            "the top-level help lacks {line:?}: {root}"
        );
    }

    let archive = stdout(&lforge(&["archive", "--help"]));
    for line in [
        "\n  ls       list entries",
        "\n  inspect  inspect the decoded",
        "--exe <PATH>        a local GTA VI executable",
    ] {
        assert!(
            archive.contains(line),
            "the archive help lacks {line:?}: {archive}"
        );
    }

    let debug = stdout(&lforge(&["debug", "archive", "--help"]));
    for line in [
        "\n  resource  show the pages",
        "\n  probe     probe the static cipher",
    ] {
        assert!(
            debug.contains(line),
            "the debug help lacks {line:?}: {debug}"
        );
    }

    // A proper name keeps its case, and so does an acronym.
    assert!(archive.contains("GTA VI archives"), "{archive}");
    assert!(debug.contains("RPF9 archive"), "{debug}");
}

#[test]
fn the_diagnostic_group_keeps_the_needed_tools() {
    let output = lforge(&["debug", "--help"]);
    assert!(output.status.success());
    let help = stdout(&output);
    assert!(help.contains("archive"));
    assert!(help.contains("names"));

    let output = lforge(&["debug", "archive", "--help"]);
    assert!(output.status.success());
    let help = stdout(&output);
    for command in [
        "resource", "probe", "registry", "verify", "census", "inspect",
    ] {
        assert!(
            help.contains(&format!("\n  {command} ")),
            "the diagnostic group does not list {command}: {help}"
        );
    }
    // Entries come from the native table of contents only, so the recovery
    // scan and the stored-TOC listing are gone. The public commands cover
    // what they reported.
    for command in ["scan", "metadata", "info", "list"] {
        assert!(
            !help.contains(&format!("\n  {command} ")),
            "the diagnostic group still lists {command}: {help}"
        );
    }
}

#[test]
fn the_removed_commands_are_not_available() {
    for args in [
        &["binary", "info", "x"][..],
        &["catalog", "validate", "x"],
        &["vehicle", "bodies"],
        &["names", "index", "x"],
        &["archive", "list", "x"],
        &["archive", "manifest", "x"],
        &["archive", "inventory", "x"],
        &["archive", "recover", "x"],
        &["archive", "metadata", "x"],
        &["archive", "probe", "x"],
        &["archive", "registry"],
        &["archive", "verify", "x"],
        &["archive", "census", "x"],
        &["archive", "resource", "x", "1"],
        &["debug", "archive", "info", "x"],
        &["debug", "archive", "list", "x"],
        &["debug", "archive", "scan", "x"],
        &["debug", "archive", "metadata", "x"],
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
fn unknown_and_missing_commands_fail_with_usage_error() {
    for args in [&["unpack"][..], &[]] {
        let output = lforge(args);
        assert_eq!(output.status.code(), Some(2));
        assert!(!stderr(&output).is_empty());
    }
}

#[test]
fn the_archive_operations_accept_an_invocation_without_an_executable() {
    // No archive exists at this path, so the operation fails, but with an
    // operation error, not a usage error: the executable is optional.
    for command in ["ls", "search", "inspect", "extract"] {
        let output = match command {
            "extract" => lforge(&["archive", "extract", "missing.rpf", "--output", "out"]),
            _ => lforge(&["archive", command, "missing.rpf"]),
        };
        assert_ne!(output.status.code(), Some(2), "{command}");
    }
    let output = lforge(&["archive", "info", "missing.rpf"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("cannot open"));
}

#[test]
fn an_unusable_executable_is_ignored_for_an_unprocessed_table() {
    // A syntactically valid --exe that cannot be read does not block a table
    // that needs no processing.
    let temp = tempfile::tempdir().unwrap();
    let exe = temp.path().join("not-an-exe.bin");
    std::fs::write(&exe, b"not an executable").unwrap();
    let archive = common::write_archive(
        temp.path(),
        "plain.rpf",
        &common::assemble(&[common::spec(b"<?xml version=\"1.0\"?><root/>")], &[]),
    );
    let output = lforge(&[
        "archive",
        "ls",
        archive.to_str().unwrap(),
        "--exe",
        exe.to_str().unwrap(),
        "--json",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["access"]["mode"], "native");
    assert!(
        document["entries"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("!unidentified")
    );
}

#[test]
fn a_search_root_that_does_not_exist_is_an_error() {
    let output = lforge(&["archive", "search", "missing-directory"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("missing-directory"));
}
