use std::{fs, path::Path};

/// Install the Cargo-built fixture under the name that selects its role. A symlink
/// would lose the tempdir and role when the service canonicalizes the executable.
/// Prefer a hard link; TMPDIR and the Cargo target may be on different filesystems.
pub fn install(path: &Path) {
    let fixture = env!("CARGO_BIN_EXE_ai-workers-test-fixture");
    fs::hard_link(fixture, path)
        .or_else(|_| fs::copy(fixture, path).map(|_| ()))
        .unwrap();
}
