//! Resolving a `_target_` string to its Python definition, cached per target.

use std::sync::Arc;
use tracing::debug;

use super::environment::{PythonConfig, resolver_environment};
use super::model::{
    DefinitionInfo, ResolveError, ResolvedDefinition, TargetShape, TargetSymbolKind,
};
use super::modules::{ModuleRef, SymbolName, vendored_module_exposes, vendored_module_name};
use super::stub_mapping::definition_with_source;

/// Interned target string for cache key deduplication.
///
/// Salsa interns these so that repeated lookups for the same `_target_`
/// value (e.g., "myapp.models.MyModel") share a single allocation
/// and use cheap identity comparison as the cache key.
#[salsa::interned]
pub struct TargetString {
    pub value: String,
}

/// Cached result of `extract_definition_info`.
///
/// Uses Arc + pointer-based equality (same pattern as `ParsedYaml`)
/// to satisfy salsa's Update requirements without expensive deep comparison.
#[derive(Clone)]
pub struct DefinitionResult {
    inner: Arc<Result<ResolvedDefinition, ResolveError>>,
}

impl DefinitionResult {
    fn from_result(result: Result<ResolvedDefinition, ResolveError>) -> Self {
        Self {
            inner: Arc::new(result),
        }
    }

    /// Get the cached result.
    pub fn get(&self) -> Result<&ResolvedDefinition, &ResolveError> {
        self.inner.as_ref().as_ref()
    }
}

impl PartialEq for DefinitionResult {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for DefinitionResult {}

/// Cached extraction of Python definition info for a `_target_` string, with
/// the runtime implementation behind it when it resolved to a stub.
///
/// Wraps `definition_with_source` with salsa caching.
/// The result is cached and only recomputed when:
/// - The target string changes (different `_target_` value)
/// - The Python configuration changes (interpreter, workspace root, or
///   site-packages `.pth` state handles)
///
/// Uses `lru=1024` to bound memory for workspaces with many distinct targets.
/// Hydra projects often reference many `_target_` strings (e.g. one per config),
/// so the bound is set well above typical workspace sizes to avoid thrashing.
#[salsa::tracked(returns(clone), no_eq, lru = 1024)]
pub fn resolved_definition<'db>(
    db: &'db dyn ty_python_semantic::Db,
    config: PythonConfig,
    target: TargetString<'db>,
) -> DefinitionResult {
    let target_str = target.value(db);
    debug!(
        target = target_str,
        "resolved_definition: executing (cache miss)"
    );

    let environment = resolver_environment(db, config);
    let mut result = definition_with_source(db, target_str, environment);

    if let Ok(def) = &result
        && def.source.is_none()
        && let Some(module) = vendored_module_name(db, def.file, environment)
        && let Some(root_symbol) = target_str
            .strip_prefix(&module)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.split('.').next())
        && !vendored_module_exposes(
            db,
            ModuleRef::new(db, module.clone()),
            SymbolName::new(db, root_symbol.to_string()),
            environment,
        )
    {
        result = Err(ResolveError::UnresolvedSymbol {
            module,
            symbol: root_symbol.to_string(),
        });
    }

    DefinitionResult::from_result(result)
}

/// The [`TargetShape`] of `target`, or `None` when it does not resolve.
///
/// `resolved_definition` is `no_eq`, so anything that reads it re-runs on
/// every Python edit. This small `Eq` value lets salsa backdate, so a reader
/// re-runs only when the shape changes.
#[salsa::tracked(returns(copy))]
pub fn target_shape<'db>(
    db: &'db dyn ty_python_semantic::Db,
    config: PythonConfig,
    target: TargetString<'db>,
) -> Option<TargetShape> {
    let result = resolved_definition(db, config, target);
    let definition = result.get().ok()?;
    let kind = match definition.definition_info {
        DefinitionInfo::Class(_) => TargetSymbolKind::Class,
        DefinitionInfo::Function(_) => TargetSymbolKind::Function,
        DefinitionInfo::Method(_) => TargetSymbolKind::Method,
    };
    let module = &definition.target_path.module;
    let module_segments = if module.is_empty() {
        0
    } else {
        module.split('.').count()
    };
    Some(TargetShape {
        module_segments,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruff_db::system::SystemPath;
    use salsa::Setter;

    use crate::database::tests::TestDb;
    use crate::python::test_support::{filesystem_root, get_simple_test_dir, system_path, test_db};

    #[test]
    fn test_target_string_interning() {
        let db = TestDb::new();
        let t1 = TargetString::new(&db, "my.Module".to_string());
        let t2 = TargetString::new(&db, "my.Module".to_string());
        let t3 = TargetString::new(&db, "other.Module".to_string());

        // Same string → same interned ID
        assert!(t1 == t2);
        // Different string → different ID
        assert!(t1 != t3);
        // Value round-trips
        assert_eq!(t1.value(&db), "my.Module");
    }

    #[test]
    fn test_cached_definition_info_valid_target() {
        let db = test_db();
        let workspace = get_simple_test_dir();
        let config = PythonConfig::frozen(&db, system_path(&workspace), None);
        let target = TargetString::new(&db, "my_module.DataLoader".to_string());
        let result = resolved_definition(&db, config, target);

        let def = result.get().expect("should resolve DataLoader");
        assert_eq!(def.symbol_name, "DataLoader");
        assert!(matches!(def.definition_info, DefinitionInfo::Class(_)));
    }

    #[test]
    fn test_cached_definition_info_invalid_target() {
        let db = TestDb::new();
        let workspace = get_simple_test_dir();
        let config = PythonConfig::frozen(&db, system_path(&workspace), None);
        let target = TargetString::new(&db, "nonexistent.Module".to_string());
        let result = resolved_definition(&db, config, target);
        assert!(result.get().is_err());
    }

    #[test]
    fn test_cached_definition_info_cache_hit() {
        let db = test_db();
        let workspace = get_simple_test_dir();
        let config = PythonConfig::frozen(&db, system_path(&workspace), None);
        let target = TargetString::new(&db, "my_module.DataLoader".to_string());

        let result1 = resolved_definition(&db, config, target);
        let result2 = resolved_definition(&db, config, target);

        // Same input, no changes — should be pointer-equal (cache hit)
        assert!(result1 == result2);
    }

    #[test]
    fn test_cached_definition_info_function_target() {
        let db = test_db();
        let workspace = get_simple_test_dir();
        let config = PythonConfig::frozen(&db, system_path(&workspace), None);
        let target = TargetString::new(&db, "my_module.create_model".to_string());
        let result = resolved_definition(&db, config, target);

        let def = result.get().expect("should resolve create_model");
        assert_eq!(def.symbol_name, "create_model");
        assert!(matches!(def.definition_info, DefinitionInfo::Function(_)));
    }

    #[test]
    fn test_cached_definition_info_invalidation_on_config_change() {
        let mut db = test_db();
        let workspace = get_simple_test_dir();
        // Mutable on purpose: production configs are frozen, but the queries
        // must still recompute if a config ever changes.
        let config = PythonConfig::new(&db, system_path(&workspace), None);

        let result1 = {
            let target = TargetString::new(&db, "my_module.DataLoader".to_string());
            resolved_definition(&db, config, target)
        };
        assert!(result1.get().is_ok());

        // Change workspace root — invalidates all cached lookups
        config
            .set_workspace_root(&mut db)
            .to(filesystem_root().join("nonexistent/path"));

        let result2 = {
            let target = TargetString::new(&db, "my_module.DataLoader".to_string());
            resolved_definition(&db, config, target)
        };
        // Result pointer should differ (recomputed, not from cache)
        assert!(result1 != result2);
    }

    #[test]
    fn test_cached_definition_info_invalidation_on_file_sync() {
        use filetime::{FileTime, set_file_mtime};
        use ruff_db::files::File;
        use std::fs;
        use tempfile::TempDir;

        // Build a temporary workspace so we can actually modify the file
        // backing the resolved target. `File::sync_path` is intentionally a
        // no-op when on-disk metadata has not changed (matches the LSP path:
        // the file watcher only fires for real changes).
        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let py_file = workspace.join("watched_module.py");
        fs::write(
            &py_file,
            "class WatchedClass:\n    \"\"\"v1\"\"\"\n    pass\n",
        )
        .expect("write v1");
        // Pin the initial mtime so the post-write bump below is unambiguous,
        // even on filesystems with second-resolution mtimes (network mounts,
        // older HFS+, ext3) where relying on the wall clock is flaky.
        set_file_mtime(&py_file, FileTime::from_unix_time(1_000_000, 0))
            .expect("set initial mtime");

        let mut db = test_db();
        let config = PythonConfig::frozen(&db, system_path(workspace), None);
        let result1 = {
            let target = TargetString::new(&db, "watched_module.WatchedClass".to_string());
            resolved_definition(&db, config, target)
        };
        assert!(result1.get().is_ok(), "should resolve WatchedClass");

        // Modify the file on disk and force the mtime to a known-newer value
        // so `sync_path` definitely sees a change. This models what the LSP
        // does when did_change_watched_files notifies us of a real change.
        fs::write(
            &py_file,
            "class WatchedClass:\n    \"\"\"v2\"\"\"\n    pass\n",
        )
        .expect("write v2");
        set_file_mtime(&py_file, FileTime::from_unix_time(2_000_000, 0))
            .expect("set updated mtime");

        let sys_path = SystemPath::from_std_path(&py_file).unwrap();
        File::sync_path(&mut db, sys_path);

        let result2 = {
            let target = TargetString::new(&db, "watched_module.WatchedClass".to_string());
            resolved_definition(&db, config, target)
        };
        assert!(
            result1 != result2,
            "memo should be invalidated after sync_path picks up the disk change"
        );
    }

    #[test]
    fn test_cached_definition_result_equality() {
        // Two separately-created results should not be pointer-equal
        let err = || Err(ResolveError::InvalidFormat("err".into()));
        let r1 = DefinitionResult::from_result(err());
        let r2 = DefinitionResult::from_result(err());
        assert!(r1 != r2);

        // Cloned result should be pointer-equal
        let r3 = r1.clone();
        assert!(r1 == r3);
    }
}
