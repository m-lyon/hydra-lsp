//! Where the text of a config comes from: an open editor buffer, or the file on disk.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_db::system::SystemPath;
use salsa::Setter;

use super::path::path_key;
use crate::rules::DiagnosticRule;
use crate::yaml::document::{Document, ParsedYaml, edited_yaml, parsed_yaml, parsed_yaml_file};
use crate::yaml::{LineEdit, inline_suppressions};

/// The text of a config: an open editor buffer, or a file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDocument {
    Open(Document),
    /// An open editor buffer, with a change that completion makes in it.
    Edited(Document, LineEdit),
    Disk(File),
    /// The Python file of a config that only `ConfigStore` holds.
    Python(File),
}

impl ConfigDocument {
    pub fn parsed(self, db: &dyn ruff_db::Db) -> ParsedYaml {
        match self {
            Self::Open(doc) => parsed_yaml(db, doc),
            Self::Edited(doc, edit) => edited_yaml(db, doc, edit),
            Self::Disk(file) => parsed_yaml_file(db, file),
            Self::Python(_) => ParsedYaml::empty(),
        }
    }

    pub(crate) fn text(self, db: &dyn ruff_db::Db) -> Cow<'_, str> {
        match self {
            Self::Open(doc) | Self::Edited(doc, _) => Cow::Borrowed(doc.text(db)),
            Self::Disk(file) | Self::Python(file) => {
                Cow::Owned(source_text(db, file).as_str().to_string())
            }
        }
    }

    /// The rules that an `ignore` comment on the line `line`, 0-based, turns off.
    pub(crate) fn ignored_rules(self, db: &dyn ruff_db::Db, line: u32) -> HashSet<DiagnosticRule> {
        let rules = |text: &str| {
            let line = text.lines().nth(line as usize);
            line.map(inline_suppressions).unwrap_or_default()
        };
        match self {
            Self::Open(doc) | Self::Edited(doc, _) => rules(doc.text(db)),
            Self::Disk(file) | Self::Python(file) => rules(source_text(db, file).as_str()),
        }
    }

    /// Whether an `ignore` comment on the line `line`, 0-based, turns off `rule`.
    pub(crate) fn ignores(self, db: &dyn ruff_db::Db, line: u32, rule: DiagnosticRule) -> bool {
        self.ignored_rules(db, line).contains(&rule)
    }
}

/// The documents that are open in the editor, by path. An open document is read in place of
/// the file on disk.
pub trait OpenDocuments {
    fn open_document(&self, path: &SystemPath) -> Option<Document>;

    fn config_document(&self, path: &SystemPath) -> Option<ConfigDocument> {
        self.open_document(path).map(ConfigDocument::Open)
    }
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
            .filter_map(|doc| Some((path_key(doc.path(db)?), doc)))
            .collect();
        Self {
            by_path: Arc::new(by_path),
        }
    }

    pub fn documents(&self) -> impl Iterator<Item = Document> + '_ {
        self.by_path.values().copied()
    }
}

impl OpenDocuments for OpenSet {
    fn open_document(&self, path: &SystemPath) -> Option<Document> {
        self.by_path.get(&path_key(path)).copied()
    }
}

/// The documents of `open`, with `edit` made in `doc`.
pub(crate) struct EditedOpen<'a> {
    pub(crate) open: &'a OpenSet,
    pub(crate) doc: Document,
    pub(crate) edit: LineEdit,
}

impl OpenDocuments for EditedOpen<'_> {
    fn open_document(&self, path: &SystemPath) -> Option<Document> {
        self.open.open_document(path)
    }

    fn config_document(&self, path: &SystemPath) -> Option<ConfigDocument> {
        Some(match self.open_document(path)? {
            doc if doc == self.doc => ConfigDocument::Edited(doc, self.edit),
            doc => ConfigDocument::Open(doc),
        })
    }
}

/// Every document the editor has opened that has a path, by path. A closed document keeps
/// its input, with no text.
#[salsa::input(singleton)]
struct EditorDocuments {
    #[returns(ref)]
    by_path: BTreeMap<String, Document>,
}

#[salsa::interned]
struct EditorPath<'db> {
    #[returns(ref)]
    key: String,
}

pub(crate) fn create_editor_documents(db: &dyn salsa::Database) {
    EditorDocuments::new(db, BTreeMap::new());
}

/// Record that the editor opened `doc`. Call it once, when the input is created.
pub fn add_editor_document(db: &mut dyn salsa::Database, doc: Document) {
    let Some(path) = doc.path(db) else {
        return;
    };
    let key = path_key(path);
    let documents = EditorDocuments::get(db);
    let mut by_path = documents.by_path(db).clone();
    by_path.insert(key, doc);
    documents.set_by_path(db).to(by_path);
}

/// The document open at the path `path`. A query reads one path at a time, so opening or
/// closing another file does not change what it read.
#[salsa::tracked(returns(copy))]
fn editor_document<'db>(db: &'db dyn salsa::Database, path: EditorPath<'db>) -> Option<Document> {
    let doc = *EditorDocuments::try_get(db)?
        .by_path(db)
        .get(path.key(db))?;
    (!doc.text(db).is_empty()).then_some(doc)
}

/// The documents open in the editor, as the database holds them. Records each path it is
/// asked for.
pub(crate) struct EditorOpen<'a> {
    db: &'a dyn salsa::Database,
    read: RefCell<Vec<String>>,
}

impl<'a> EditorOpen<'a> {
    pub(crate) fn new(db: &'a dyn salsa::Database) -> Self {
        Self {
            db,
            read: RefCell::default(),
        }
    }

    /// The keys of the paths it was asked for.
    pub(crate) fn into_read(self) -> Vec<String> {
        let mut read = self.read.into_inner();
        read.sort_unstable();
        read.dedup();
        read
    }
}

impl OpenDocuments for EditorOpen<'_> {
    fn open_document(&self, path: &SystemPath) -> Option<Document> {
        let key = path_key(path);
        self.read.borrow_mut().push(key.clone());
        editor_document(self.db, EditorPath::new(self.db, key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::path::path_text_key;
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
        let key = |path: &str| path_text_key(path, true);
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
        assert_eq!(path_text_key(r"/c:/a\b.yaml", false), r"/c:/a\b.yaml");
    }
}
