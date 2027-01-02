// ---------------------------------------------------------------------------
// Copyright:   (c) 2027 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Regression tests for the crate-wide unsafe-code policy and the
//! env-mutation seam (issue #200).

use std::{
    fs,
    path::{Path, PathBuf},
};

/// Collect every Rust source file below `dir`.
fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|err| {
        panic!("failed to read {}: {err}", dir.display())
    });
    for entry in entries {
        let path = entry.expect("directory entry must be readable").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn crate_root_forbids_unsafe_code() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = manifest_dir.join("src/main.rs");
    let source = fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!("failed to read {}: {err}", path.display())
    });
    assert!(
        source.contains("#![forbid(unsafe_code)]"),
        "crate root src/main.rs must contain #![forbid(unsafe_code)]"
    );
}

#[test]
fn gui_sources_never_mutate_the_process_environment() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src_dir = manifest_dir.join("src");
    let mut sources = Vec::new();
    rust_sources(&src_dir, &mut sources);
    assert!(!sources.is_empty(), "no Rust sources found under src");

    for path in sources {
        let source = fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!("failed to read {}: {err}", path.display())
        });
        assert!(
            !source.contains("std::env::set_var"),
            "{} must not contain std::env::set_var",
            path.display()
        );
    }
}
