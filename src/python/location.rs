//! Places in Python files.

use ruff_db::files::File;
use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::Range;

/// A class, by the file that defines it and its name there.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClassRef {
    pub file: File,
    pub name: String,
}

/// A place in a Python file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonLocation {
    pub file: File,
    pub path: SystemPathBuf,
    pub range: Range,
}
