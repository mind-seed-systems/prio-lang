//! A physical scratch root shared by test fixtures in the workspace.

use std::path::{Path, PathBuf};

pub(crate) fn scratch_root() -> PathBuf {
    if let Some(path) = std::env::var_os("PRIO_TEST_SCRATCH") {
        let root = PathBuf::from(path);
        assert!(
            root.is_absolute(),
            "PRIO_TEST_SCRATCH must be an absolute path"
        );
        root
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("the workspace root")
            .join("target/prio-tests")
    }
}
