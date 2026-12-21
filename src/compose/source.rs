//! Where the text of a config comes from: an open editor buffer, or the file on disk.

use std::collections::BTreeMap;
use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_db::system::SystemPath;

use crate::yaml::document::{Document, ParsedYaml, parsed_yaml, parsed_yaml_file};

/// The text of a config: an open editor buffer, or a file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDocument {
    Open(Document),
    Disk(File),
}

impl ConfigDocument {
    pub fn parsed(self, db: &dyn ruff_db::Db) -> ParsedYaml {
        match self {
            Self::Open(doc) => parsed_yaml(db, doc),
            Self::Disk(file) => parsed_yaml_file(db, file),
        }
    }

    /// The text of the line `line`, 0-based.
    pub fn line(self, db: &dyn ruff_db::Db, line: u32) -> Option<String> {
        let nth = |text: &str| text.lines().nth(line as usize).map(str::to_string);
        match self {
            Self::Open(doc) => nth(doc.text(db)),
            Self::Disk(file) => nth(source_text(db, file).as_str()),
        }
    }
}

/// The documents that are open in the editor, by path. An open document is read in place of
/// the file on disk.
pub trait OpenDocuments {
    fn open_document(&self, path: &SystemPath) -> Option<Document>;
}

/// No document is open: every config is read from disk.
pub struct NoOpenDocuments;

impl OpenDocuments for NoOpenDocuments {
    fn open_document(&self, _path: &SystemPath) -> Option<Document> {
        None
    }
}

impl<F: Fn(&SystemPath) -> Option<Document>> OpenDocuments for F {
    fn open_document(&self, path: &SystemPath) -> Option<Document> {
        self(path)
    }
}

/// The documents that are open in the editor, by path, as they were when the protocol
/// thread made a job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct OpenSet {
    by_path: Arc<BTreeMap<String, Document>>,
}

impl OpenSet {
    /// Index `documents` by path. A closed document keeps its input, with no text: it is
    /// left out, as is a document with no path.
    pub fn new(db: &dyn salsa::Database, documents: impl IntoIterator<Item = Document>) -> Self {
        let by_path = documents
            .into_iter()
            .filter(|doc| !doc.text(db).is_empty())
            .filter_map(|doc| Some((path_key(doc.path(db)?.as_str(), cfg!(windows)), doc)))
            .collect();
        Self {
            by_path: Arc::new(by_path),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }

    pub fn documents(&self) -> impl Iterator<Item = Document> + '_ {
        self.by_path.values().copied()
    }
}

impl OpenDocuments for OpenSet {
    fn open_document(&self, path: &SystemPath) -> Option<Document> {
        self.by_path
            .get(&path_key(path.as_str(), cfg!(windows)))
            .copied()
    }
}

/// Whether `a` and `b` name one file.
pub(crate) fn same_path(a: &SystemPath, b: &SystemPath) -> bool {
    path_key(a.as_str(), cfg!(windows)) == path_key(b.as_str(), cfg!(windows))
}

fn path_key(path: &str, windows: bool) -> String {
    if !windows {
        return path.to_string();
    }
    let mut key = path.replace('/', "\\");
    if key.as_bytes().get(1) == Some(&b':') {
        key[..1].make_ascii_uppercase();
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::HydraDatabase;
    use crate::python::test_support::filesystem_root;

    #[test]
    fn an_open_set_skips_closed_and_unknown_documents() {
        let root = filesystem_root();
        let mut db = HydraDatabase::new(&root);
        let path = |name: &str| root.join(name);
        let open = Document::new(&db, "a: 1\n".to_string(), 1, Some(path("open.yaml")));
        let closed = Document::new(&db, "b: 2\n".to_string(), 1, Some(path("closed.yaml")));
        let untitled = Document::new(&db, "c: 3\n".to_string(), 1, None);
        closed.close(&mut db);

        let set = OpenSet::new(&db, [open, closed, untitled]);

        assert_eq!(set.open_document(&path("open.yaml")), Some(open));
        assert_eq!(set.open_document(&path("closed.yaml")), None);
        assert_eq!(set.open_document(&path("other.yaml")), None);
        assert_eq!(set, OpenSet::new(&db, [untitled, open]));
        assert_ne!(set, OpenSet::default());
    }

    #[test]
    fn path_key_joins_the_windows_forms_of_one_path() {
        let key = |path: &str| path_key(path, true);
        assert_eq!(
            key(r"c:\Users\me\conf\db\new.yaml"),
            r"C:\Users\me\conf\db\new.yaml"
        );
        assert_eq!(
            key(r"C:\Users\me\conf\db/new.yaml"),
            r"C:\Users\me\conf\db\new.yaml"
        );
        assert_eq!(key(r"\\server\share\a.yaml"), r"\\server\share\a.yaml");
        // Elsewhere a `\` is a file name character, and the case of a name counts.
        assert_eq!(path_key(r"/c:/a\b.yaml", false), r"/c:/a\b.yaml");
    }
}
