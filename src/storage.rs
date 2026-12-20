//! Everything the service keeps for itself lives under one directory:
//! `HEYA_METADATA_DATA_DIR`, or `.data` in the working directory.
use std::{ffi::OsString, path::PathBuf, sync::LazyLock};

fn named() -> Option<OsString> {
    std::env::var_os("HEYA_METADATA_DATA_DIR").filter(|dir| !dir.is_empty())
}

static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    let root = named().map_or_else(|| PathBuf::from(".data"), PathBuf::from);
    // Resolve once so a later change of directory cannot move the data.
    std::path::absolute(&root).unwrap_or(root)
});

/// A directory under the data root. Callers create it when they use it.
pub fn dir(name: &str) -> PathBuf {
    ROOT.join(name)
}

/// Whether the operator named the data root rather than relying on the default.
pub fn configured() -> bool {
    named().is_some()
}
