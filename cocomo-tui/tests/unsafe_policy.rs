// ---------------------------------------------------------------------------
// Copyright:   (c) 2027 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Regression test for the crate-wide unsafe-code policy (issue #200).

use std::{fs, path::Path};

#[test]
fn crate_roots_forbid_unsafe_code() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    for root in ["src/lib.rs", "src/main.rs"] {
        let path = manifest_dir.join(root);
        let source = fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!("failed to read {}: {err}", path.display())
        });
        assert!(
            source.contains("#![forbid(unsafe_code)]"),
            "crate root {root} must contain #![forbid(unsafe_code)]"
        );
    }
}
