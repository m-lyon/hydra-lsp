//! Where the text of a config comes from: an open editor buffer, or the file on disk.

use ruff_db::files::File;
use ruff_db::system::SystemPath;

use crate::yaml::document::{DocumentInput, ParsedYaml, parsed_yaml, parsed_yaml_file};

/// The text of a config: an open editor buffer, or a file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDocument {
    Open(DocumentInput),
    Disk(File),
}

impl ConfigDocument {
    pub fn parsed(self, db: &dyn ruff_db::Db) -> ParsedYaml {
        match self {
            Self::Open(input) => parsed_yaml(db, input),
            Self::Disk(file) => parsed_yaml_file(db, file),
        }
    }
}

/// The documents that are open in the editor, by path. An open document is read in place of
/// the file on disk.
pub trait OpenDocuments {
    fn open_document(&self, path: &SystemPath) -> Option<DocumentInput>;
}

/// No document is open: every config is read from disk.
pub struct NoOpenDocuments;

impl OpenDocuments for NoOpenDocuments {
    fn open_document(&self, _path: &SystemPath) -> Option<DocumentInput> {
        None
    }
}

impl<F: Fn(&SystemPath) -> Option<DocumentInput>> OpenDocuments for F {
    fn open_document(&self, path: &SystemPath) -> Option<DocumentInput> {
        self(path)
    }
}
