use std::sync::Arc;

use salsa::Setter;
use tracing::debug;

use crate::python::cache::{PythonConfig, TargetString, target_shape};
use crate::yaml::{HydraSemanticToken, ParsedContent, YamlParseError, YamlParser};

/// A salsa input representing a document's source text.
///
/// Each open document in the editor gets one of these. When the editor
/// sends `didChange`, we update the text field, which automatically
/// invalidates all dependent cached queries (like `parsed_yaml`).
#[salsa::input]
pub struct DocumentInput {
    /// The full text of the document.
    pub text: String,

    /// The document version from the LSP protocol.
    #[returns(copy)]
    pub version: i32,
}

impl DocumentInput {
    /// Soft-close the document: drop the source text so salsa releases the
    /// per-document `String` (the dominant cost) while keeping the input slot
    /// alive for reuse on a future `did_open` for the same URI.
    ///
    /// Salsa exposes no API to remove an `#[salsa::input]` from storage
    /// (verified against salsa v0.26.2). This method matches the soft-close
    /// idiom used by `ruff_db::files::VirtualFile::close`, which sets a
    /// status field rather than deleting the input.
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
/// Depends on `DocumentInput::text`, so it automatically invalidates
/// when the document content changes. Bounded with `lru=512`.
#[salsa::tracked(returns(copy), lru = 512)]
pub fn is_hydra_file(db: &dyn salsa::Database, input: DocumentInput) -> bool {
    debug!("is_hydra_file: executing (cache miss)");
    let text = input.text(db);
    YamlParser::is_hydra_file(text)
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
pub fn parsed_yaml(db: &dyn salsa::Database, input: DocumentInput) -> ParsedYaml {
    debug!("parsed_yaml: executing (cache miss)");
    let text = input.text(db);
    ParsedYaml::new(YamlParser::parse(text))
}

/// Cached semantic-token list for a document.
///
/// Derives the token list from `parsed_yaml` — so it is automatically
/// invalidated whenever the document text changes — and colours each
/// `_target_` from its resolved [`target_shape`], which re-runs it only when a
/// Python edit changes a shape. On the warm path this is a single salsa hit
/// that returns the cached `Vec` without re-tokenising.
#[salsa::tracked(lru = 256)]
pub fn semantic_tokens(
    db: &dyn ty_python_semantic::Db,
    input: DocumentInput,
    config: PythonConfig,
) -> Vec<HydraSemanticToken> {
    debug!("semantic_tokens: executing (cache miss)");
    let parsed = parsed_yaml(db, input);
    let Ok(content) = parsed.result() else {
        return Vec::new();
    };
    content.extract_semantic_tokens(|target| {
        target_shape(db, config, TargetString::new(db, target.to_string()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::tests::TestDb;
    use crate::python::test_support::filesystem_root;
    use crate::yaml::SemanticTokenType;

    fn hydra_yaml() -> &'static str {
        "# @hydra\nmodel:\n  _target_: my.Module\n  param: 42\n"
    }

    fn non_hydra_yaml() -> &'static str {
        "server:\n  host: localhost\n  port: 8080\n"
    }

    /// A config whose workspace holds no Python, so no target resolves.
    fn empty_config(db: &TestDb) -> PythonConfig {
        PythonConfig::frozen(
            db,
            filesystem_root().join("empty-workspace"),
            Some("/nonexistent/python".into()),
        )
    }

    #[test]
    fn test_document_input_fields() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, "hello".to_string(), 1);
        assert_eq!(input.text(&db), "hello");
        assert_eq!(input.version(&db), 1);
    }

    #[test]
    fn test_document_input_update() {
        let mut db = TestDb::new();
        let input = DocumentInput::new(&db, "v1".to_string(), 1);
        assert_eq!(input.text(&db), "v1");

        input.set_text(&mut db).to("v2".to_string());
        input.set_version(&mut db).to(2);
        assert_eq!(input.text(&db), "v2");
        assert_eq!(input.version(&db), 2);
    }

    #[test]
    fn test_is_hydra_file_true() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 1);
        assert!(is_hydra_file(&db, input));
    }

    #[test]
    fn test_is_hydra_file_false() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, non_hydra_yaml().to_string(), 1);
        assert!(!is_hydra_file(&db, input));
    }

    #[test]
    fn test_is_hydra_file_invalidation() {
        let mut db = TestDb::new();
        let input = DocumentInput::new(&db, non_hydra_yaml().to_string(), 1);
        assert!(!is_hydra_file(&db, input));

        // Change content to a Hydra file — cached result should invalidate
        input.set_text(&mut db).to(hydra_yaml().to_string());
        input.set_version(&mut db).to(2);
        assert!(is_hydra_file(&db, input));
    }

    #[test]
    fn test_parsed_yaml_success() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 1);
        let parsed = parsed_yaml(&db, input);
        assert!(parsed.is_ok());

        let content = parsed.result().unwrap();
        assert!(!content.hydra_objects.is_empty());
        assert_eq!(content.hydra_objects[0].target.value, "my.Module");
    }

    #[test]
    fn test_parsed_yaml_invalid() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, ":\n  - :\n  bad yaml [[[".to_string(), 1);
        let parsed = parsed_yaml(&db, input);
        assert!(!parsed.is_ok());
        assert!(parsed.result().is_err());
    }

    #[test]
    fn test_parsed_yaml_non_hydra() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, non_hydra_yaml().to_string(), 1);
        let parsed = parsed_yaml(&db, input);
        // Non-hydra YAML still parses successfully — just no targets
        assert!(parsed.is_ok());
        let content = parsed.result().unwrap();
        assert!(content.hydra_objects.is_empty());
    }

    #[test]
    fn test_parsed_yaml_invalidation() {
        let mut db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 1);

        let parsed1 = parsed_yaml(&db, input);
        assert_eq!(
            parsed1.result().unwrap().hydra_objects[0].target.value,
            "my.Module"
        );

        // Update text — should reparse
        input
            .set_text(&mut db)
            .to("# @hydra\nother:\n  _target_: other.Class\n".to_string());
        input.set_version(&mut db).to(2);

        let parsed2 = parsed_yaml(&db, input);
        assert_eq!(
            parsed2.result().unwrap().hydra_objects[0].target.value,
            "other.Class"
        );
    }

    #[test]
    fn test_parsed_yaml_cache_returns_same_arc() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 1);

        let parsed1 = parsed_yaml(&db, input);
        let parsed2 = parsed_yaml(&db, input);
        // Same input, no changes — should be pointer-equal (same Arc)
        assert!(parsed1 == parsed2);
    }

    #[test]
    fn test_close_drops_text_and_invalidates() {
        let mut db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 7);

        // Warm cache so we can verify invalidation downstream.
        assert!(is_hydra_file(&db, input));

        input.close(&mut db);

        assert_eq!(input.text(&db), "");
        // `version` mirrors the LSP protocol version and is left untouched by
        // close; it's the next `did_open` that overwrites it.
        assert_eq!(input.version(&db), 7);

        // After close, the same input observed against empty text — no
        // hydra markers, no targets — so `is_hydra_file` flips to false.
        assert!(!is_hydra_file(&db, input));
    }

    #[test]
    fn test_semantic_tokens_hydra_file() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 1);
        let config = empty_config(&db);
        let tokens = semantic_tokens(&db, input, config);
        // "my.Module" → at least a namespace token + a class token + a property token
        assert!(!tokens.is_empty(), "should produce tokens for a hydra file");
    }

    #[test]
    fn test_semantic_tokens_non_hydra_file() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, non_hydra_yaml().to_string(), 1);
        let config = empty_config(&db);
        let tokens = semantic_tokens(&db, input, config);
        // Non-hydra YAML has no targets → no tokens
        assert!(
            tokens.is_empty(),
            "should produce no tokens for a non-hydra file"
        );
    }

    #[test]
    fn test_semantic_tokens_cache_returns_same_slice() {
        let db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 1);
        let config = empty_config(&db);
        let t1 = semantic_tokens(&db, input, config) as *const _;
        let t2 = semantic_tokens(&db, input, config) as *const _;
        // Both calls return a reference to the same cached allocation.
        assert!(std::ptr::eq(t1, t2), "should be the same cached Vec");
    }

    #[test]
    fn test_semantic_tokens_invalidates_on_change() {
        let mut db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 1);
        let config = empty_config(&db);
        let count_before = semantic_tokens(&db, input, config).len();

        // Change content to add a second target — token count should increase.
        input.set_text(&mut db).to(
            "# @hydra\nmodel:\n  _target_: my.Module\n  param: 42\nother:\n  _target_: other.Class\n"
                .to_string(),
        );
        input.set_version(&mut db).to(2);

        let count_after = semantic_tokens(&db, input, config).len();
        assert!(
            count_after > count_before,
            "token count should increase after adding a second target"
        );
    }

    #[test]
    fn test_close_then_reopen_reuses_input_and_recomputes() {
        let mut db = TestDb::new();
        let input = DocumentInput::new(&db, hydra_yaml().to_string(), 1);
        assert!(is_hydra_file(&db, input));
        let original_id = input;

        input.close(&mut db);
        assert!(!is_hydra_file(&db, input));

        // Simulate did_open on the same URI: the backend looks up the
        // existing input via `document_inputs.get(...)` and re-applies
        // set_text/set_version. The DocumentInput id is unchanged.
        input
            .set_text(&mut db)
            .to("# @hydra\nother:\n  _target_: c.D\n".to_string());
        input.set_version(&mut db).to(2);

        assert!(input == original_id, "did_open should reuse the same input");
        assert!(is_hydra_file(&db, input));
        let parsed = parsed_yaml(&db, input);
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
        let input = DocumentInput::new(&db, yaml.to_string(), 1);
        let parsed = parsed_yaml(&db, input);
        let content = parsed.result().unwrap();
        assert_eq!(content.hydra_objects.len(), 2);
    }

    const MODELS_PY: &str = "\
class partial:
    pass


def MakeModel():
    pass


class Factory:
    @classmethod
    def from_config(cls, config):
        pass

    class Inner:
        pass


class Outer:
    factory = Factory


class Twice:
    outer = Outer
";

    /// A workspace with `pkg/models.py` holding `source`, and a config for it.
    fn models_workspace(db: &mut TestDb, source: &str) -> PythonConfig {
        use ruff_db::system::DbWithWritableSystem;

        let workspace = filesystem_root().join("workspace");
        db.write_file(workspace.join("pkg/__init__.py"), "")
            .expect("write __init__");
        db.write_file(workspace.join("pkg/models.py"), source)
            .expect("write models");
        let config = PythonConfig::frozen(db, workspace, Some("/nonexistent/python".into()));
        db.set_python_config(config);
        config
    }

    /// The `(text, type)` of each token on the `_target_` value of `target`.
    fn target_tokens(
        db: &TestDb,
        config: PythonConfig,
        target: &str,
    ) -> Vec<(String, SemanticTokenType)> {
        let line = format!("  _target_: {target}");
        let input = DocumentInput::new(db, format!("# @hydra\nobj:\n{line}\n"), 1);
        semantic_tokens(db, input, config)
            .iter()
            .filter(|t| t.line == 2 && t.token_type != SemanticTokenType::Property)
            .map(|t| {
                let start = t.start_char as usize;
                let text = line[start..start + t.length as usize].to_string();
                (text, t.token_type)
            })
            .collect()
    }

    fn tokens(expected: &[(&str, SemanticTokenType)]) -> Vec<(String, SemanticTokenType)> {
        expected
            .iter()
            .map(|(text, ty)| (text.to_string(), *ty))
            .collect()
    }

    #[test]
    fn test_semantic_tokens_use_resolved_kinds() {
        use SemanticTokenType::{Class, Function, Method, Namespace};

        let mut db = TestDb::new();
        let config = models_workspace(&mut db, MODELS_PY);

        assert_eq!(
            target_tokens(&db, config, "pkg.models.partial"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("partial", Class)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.MakeModel"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("MakeModel", Function)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.Factory.from_config"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("Factory", Class),
                ("from_config", Method)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.Factory.Inner"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("Factory", Class),
                ("Inner", Class)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.Outer.factory.from_config"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("Outer", Class),
                ("factory", Class),
                ("from_config", Method)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.Twice.outer.factory"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("Twice", Class),
                ("outer", Class),
                ("factory", Class)
            ])
        );
    }

    #[test]
    fn test_semantic_tokens_fall_back_for_unresolved_targets() {
        use SemanticTokenType::{Class, Namespace};

        let mut db = TestDb::new();
        let config = models_workspace(&mut db, MODELS_PY);

        assert_eq!(
            target_tokens(&db, config, "missing.Outer.Inner"),
            tokens(&[
                ("missing", Namespace),
                ("Outer", Namespace),
                ("Inner", Class)
            ])
        );
    }

    /// A Python edit re-runs `semantic_tokens` only when it changes the shape
    /// of a target the document names.
    #[test]
    fn test_semantic_tokens_rerun_only_when_a_shape_changes() {
        use ruff_db::system::DbWithWritableSystem;

        let (mut db, log) = TestDb::with_execution_log();
        let config = models_workspace(&mut db, MODELS_PY);
        let models = filesystem_root().join("workspace/pkg/models.py");
        let input = DocumentInput::new(
            &db,
            "# @hydra\nobj:\n  _target_: pkg.models.partial\n".to_string(),
            1,
        );
        let ran_tokens = |db: &TestDb| {
            semantic_tokens(db, input, config);
            db.take_executed(&log)
                .iter()
                .any(|name| name == "semantic_tokens")
        };
        assert!(ran_tokens(&db), "the first request computes the tokens");

        db.write_file(&models, format!("{MODELS_PY}\nEXTRA = 1\n"))
            .expect("edit models");
        assert!(
            !ran_tokens(&db),
            "an edit that keeps every shape must not re-run semantic_tokens"
        );

        db.write_file(
            &models,
            MODELS_PY.replace("class partial:", "def partial():"),
        )
        .expect("edit models");
        assert!(
            ran_tokens(&db),
            "an edit that turns the class into a function must re-run semantic_tokens"
        );
        let tokens = semantic_tokens(&db, input, config);
        assert_eq!(
            tokens.last().map(|t| t.token_type),
            Some(SemanticTokenType::Function)
        );
    }
}
