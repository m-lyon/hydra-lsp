use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use salsa::Setter;
use tracing::debug;

use super::{LineEdit, ParsedContent, YamlParseError, is_hydra_text, parse};

/// A salsa input representing a document's source text.
///
/// Each open document in the editor gets one of these. When the editor
/// sends `didChange`, we update the text field, which automatically
/// invalidates all dependent cached queries (like `parsed_yaml`).
#[salsa::input(debug)]
pub struct Document {
    /// The full text of the document.
    pub text: String,

    /// The document version from the LSP protocol.
    #[returns(copy)]
    pub version: i32,

    /// The path, set once when the document is created.
    #[get(stored_path)]
    #[returns(as_deref)]
    path: Option<SystemPathBuf>,
}

impl Document {
    /// The absolute path of the file the document holds, or `None` when it has no file.
    ///
    /// The path never changes. An editor reports a rename as a close and an open of
    /// a new URI, which creates a new `Document`.
    pub fn path(self, db: &dyn salsa::Database) -> Option<&SystemPath> {
        self.stored_path(db)
    }

    /// Soft-close the document: drop the source text so salsa releases the
    /// per-document `String` (the dominant cost) while keeping the input slot
    /// alive for reuse on a future `did_open` for the same URI.
    ///
    /// Salsa exposes no API to remove an `#[salsa::input]` from storage. This
    /// method matches the soft-close idiom used by `ruff_db::files::VirtualFile::close`,
    /// which sets a status field rather than deleting the input.
    ///
    /// Reopening the same URI replays `set_text`/`set_version` on the same
    /// input — that's the existing `did_change` code path, so dependent
    /// queries (`is_hydra_file`, `parsed_yaml`) recompute against the new
    /// text correctly.
    pub fn close(self, db: &mut dyn salsa::Database) {
        self.set_text(db).to(String::new());
    }
}

/// Cached result of parsing a YAML file.
///
/// Wraps the parse result in an `Arc` for cheap cloning and uses
/// pointer-based equality (similar to ruff_db's `ParsedModule`) so
/// that salsa's tracked functions compile without requiring deep
/// structural equality on `ParsedContent`.
#[derive(Clone)]
pub struct ParsedYaml {
    inner: Arc<Result<ParsedContent, String>>,
}

impl ParsedYaml {
    fn new(result: Result<ParsedContent, YamlParseError>) -> Self {
        Self {
            inner: Arc::new(result.map_err(|e| e.to_string())),
        }
    }

    /// The parse of a file that is not YAML.
    pub(crate) fn empty() -> Self {
        Self::new(parse(""))
    }

    /// Get the parse result.
    pub fn result(&self) -> Result<&ParsedContent, &str> {
        self.inner.as_ref().as_ref().map_err(|e| e.as_str())
    }

    /// Returns true if parsing succeeded.
    #[cfg(test)]
    pub fn is_ok(&self) -> bool {
        self.inner.is_ok()
    }
}

impl PartialEq for ParsedYaml {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for ParsedYaml {}

/// Cached check for whether a file is a Hydra configuration file.
///
/// Depends on `Document::text`, so it automatically invalidates
/// when the document content changes. Bounded with `lru=512`.
#[salsa::tracked(returns(copy), lru = 512)]
pub fn is_hydra_file(db: &dyn salsa::Database, doc: Document) -> bool {
    debug!("is_hydra_file: executing (cache miss)");
    let text = doc.text(db);
    is_hydra_text(text)
}

/// Cached YAML parsing for a document.
///
/// Returns the full `ParsedContent` (hydra objects, target line maps, etc.)
/// cached by Salsa. Only re-parses when the document text changes.
///
/// Uses `no_eq` to always propagate changes to dependents (avoids
/// expensive structural comparison of parsed YAML).
/// Uses `lru=512` to bound memory usage for large workspaces while
/// comfortably exceeding the number of YAML files an editor typically
/// has open at once.
#[salsa::tracked(returns(clone), no_eq, lru = 512)]
pub fn parsed_yaml(db: &dyn salsa::Database, doc: Document) -> ParsedYaml {
    debug!("parsed_yaml: executing (cache miss)");
    let text = doc.text(db);
    ParsedYaml::new(parse(text))
}

/// The parse of `doc` with `edit` made in it.
#[salsa::tracked(returns(clone), no_eq, lru = 16)]
pub fn edited_yaml(db: &dyn salsa::Database, doc: Document, edit: LineEdit) -> ParsedYaml {
    ParsedYaml::new(parse(&edit.apply(doc.text(db))))
}

/// Cached YAML parsing for a file on disk, for a config that is not open in the editor.
///
/// Depends on the text of `file`, so it is parsed again after `File::sync_path` reports a
/// change to it.
#[salsa::tracked(returns(clone), no_eq, lru = 512)]
pub fn parsed_yaml_file(db: &dyn ruff_db::Db, file: File) -> ParsedYaml {
    debug!("parsed_yaml_file: executing (cache miss)");
    ParsedYaml::new(parse(source_text(db, file).as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::tests::TestDb;

    fn hydra_yaml() -> &'static str {
        "# @hydra\nmodel:\n  _target_: my.Module\n  param: 42\n"
    }

    fn non_hydra_yaml() -> &'static str {
        "server:\n  host: localhost\n  port: 8080\n"
    }

    #[test]
    fn test_document_fields() {
        let db = TestDb::new();
        let doc = Document::new(&db, "hello".to_string(), 1, None);
        assert_eq!(doc.text(&db), "hello");
        assert_eq!(doc.version(&db), 1);
    }

    #[test]
    fn test_document_update() {
        let mut db = TestDb::new();
        let doc = Document::new(&db, "v1".to_string(), 1, None);
        assert_eq!(doc.text(&db), "v1");

        doc.set_text(&mut db).to("v2".to_string());
        doc.set_version(&mut db).to(2);
        assert_eq!(doc.text(&db), "v2");
        assert_eq!(doc.version(&db), 2);
    }

    #[test]
    fn test_is_hydra_file_true() {
        let db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 1, None);
        assert!(is_hydra_file(&db, doc));
    }

    #[test]
    fn test_is_hydra_file_false() {
        let db = TestDb::new();
        let doc = Document::new(&db, non_hydra_yaml().to_string(), 1, None);
        assert!(!is_hydra_file(&db, doc));
    }

    #[test]
    fn test_is_hydra_file_invalidation() {
        let mut db = TestDb::new();
        let doc = Document::new(&db, non_hydra_yaml().to_string(), 1, None);
        assert!(!is_hydra_file(&db, doc));

        // Change content to a Hydra file — cached result should invalidate
        doc.set_text(&mut db).to(hydra_yaml().to_string());
        doc.set_version(&mut db).to(2);
        assert!(is_hydra_file(&db, doc));
    }

    #[test]
    fn test_parsed_yaml_success() {
        let db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 1, None);
        let parsed = parsed_yaml(&db, doc);
        assert!(parsed.is_ok());

        let content = parsed.result().unwrap();
        assert!(!content.hydra_objects.is_empty());
        assert_eq!(content.hydra_objects[0].target.value, "my.Module");
    }

    #[test]
    fn test_parsed_yaml_invalid() {
        let db = TestDb::new();
        let doc = Document::new(&db, ":\n  - :\n  bad yaml [[[".to_string(), 1, None);
        let parsed = parsed_yaml(&db, doc);
        assert!(!parsed.is_ok());
        assert!(parsed.result().is_err());
    }

    #[test]
    fn test_parsed_yaml_non_hydra() {
        let db = TestDb::new();
        let doc = Document::new(&db, non_hydra_yaml().to_string(), 1, None);
        let parsed = parsed_yaml(&db, doc);
        // Non-hydra YAML still parses successfully — just no targets
        assert!(parsed.is_ok());
        let content = parsed.result().unwrap();
        assert!(content.hydra_objects.is_empty());
    }

    #[test]
    fn test_parsed_yaml_invalidation() {
        let mut db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 1, None);

        let parsed1 = parsed_yaml(&db, doc);
        assert_eq!(
            parsed1.result().unwrap().hydra_objects[0].target.value,
            "my.Module"
        );

        // Update text — should reparse
        doc.set_text(&mut db)
            .to("# @hydra\nother:\n  _target_: other.Class\n".to_string());
        doc.set_version(&mut db).to(2);

        let parsed2 = parsed_yaml(&db, doc);
        assert_eq!(
            parsed2.result().unwrap().hydra_objects[0].target.value,
            "other.Class"
        );
    }

    #[test]
    fn test_parsed_yaml_cache_returns_same_arc() {
        let db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 1, None);

        let parsed1 = parsed_yaml(&db, doc);
        let parsed2 = parsed_yaml(&db, doc);
        // Same input, no changes — should be pointer-equal (same Arc)
        assert!(parsed1 == parsed2);
    }

    #[test]
    fn test_close_drops_text_and_invalidates() {
        let mut db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 7, None);

        // Warm cache so we can verify invalidation downstream.
        assert!(is_hydra_file(&db, doc));

        doc.close(&mut db);

        assert_eq!(doc.text(&db), "");
        // `version` mirrors the LSP protocol version and is left untouched by
        // close; it's the next `did_open` that overwrites it.
        assert_eq!(doc.version(&db), 7);

        // After close, the same input observed against empty text — no
        // hydra markers, no targets — so `is_hydra_file` flips to false.
        assert!(!is_hydra_file(&db, doc));
    }

    #[test]
    fn test_close_then_reopen_reuses_input_and_recomputes() {
        let mut db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 1, None);
        assert!(is_hydra_file(&db, doc));
        let original_id = doc;

        doc.close(&mut db);
        assert!(!is_hydra_file(&db, doc));

        // Simulate did_open on the same URI: the backend looks up the
        // existing input via `document(...)` and re-applies
        // set_text/set_version. The Document id is unchanged.
        doc.set_text(&mut db)
            .to("# @hydra\nother:\n  _target_: c.D\n".to_string());
        doc.set_version(&mut db).to(2);

        assert!(doc == original_id, "did_open should reuse the same input");
        assert!(is_hydra_file(&db, doc));
        let parsed = parsed_yaml(&db, doc);
        assert_eq!(
            parsed.result().unwrap().hydra_objects[0].target.value,
            "c.D"
        );
    }

    #[test]
    fn test_parsed_yaml_multiple_targets() {
        let db = TestDb::new();
        let yaml = r#"# @hydra
model:
  _target_: my.Model
  size: 10
optimizer:
  _target_: torch.optim.Adam
  lr: 0.001
"#;
        let doc = Document::new(&db, yaml.to_string(), 1, None);
        let parsed = parsed_yaml(&db, doc);
        let content = parsed.result().unwrap();
        assert_eq!(content.hydra_objects.len(), 2);
    }
}
