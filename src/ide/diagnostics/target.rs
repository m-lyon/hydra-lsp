use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};

use super::diagnostic::diagnostic_in;
use crate::python::definition::{TargetString, resolved_definition};
use crate::python::environment::{PythonConfig, resolver_environment};
use crate::python::model::{DefinitionInfo, ResolveError};
use crate::python::modules::is_builtin_symbol;
use crate::python::typeshed::BUILTINS_MODULE;
use crate::rules::DiagnosticRule;
use crate::yaml::HydraObject;

/// Validate a Hydra `_target_` entry. Returns diagnostics and optionally the resolved
/// DefinitionInfo.
pub(super) fn validate_target(
    db: &dyn ty_python_semantic::Db,
    hydra_obj: &HydraObject,
    suppressions: &HashSet<DiagnosticRule>,
    python_config: PythonConfig,
) -> (Vec<Diagnostic>, Option<DefinitionInfo>) {
    let mut diagnostics = Vec::new();
    if hydra_obj.has_missing_target() || hydra_obj.has_interpolated_target() {
        return (diagnostics, None);
    }

    let target = TargetString::new(db, hydra_obj.target.value.clone());
    let cached = resolved_definition(db, python_config, target);
    match cached.get() {
        Ok(def) => (diagnostics, Some(def.definition_info.clone())),
        Err(err) => {
            let rule = err.rule();
            let msg = match err {
                ResolveError::InvalidFormat(_) => {
                    format!("{}. {}", err, target_format_hint(db, target, python_config))
                }
                ResolveError::UnresolvedModule(_) | ResolveError::UnresolvedSymbol { .. } => {
                    err.to_string()
                }
            };
            if !hydra_obj.rule_suppressed(rule, suppressions) {
                diagnostics.push(diagnostic_in(
                    hydra_obj.target_range(),
                    DiagnosticSeverity::ERROR,
                    Some(rule),
                    msg,
                ));
            }
            (diagnostics, None)
        }
    }
}

impl ResolveError {
    /// The diagnostic rule a failed `_target_` lookup is reported under.
    ///
    /// Lives here rather than beside `ResolveError` so `python::model` does
    /// not depend on `diagnostics`.
    pub fn rule(&self) -> DiagnosticRule {
        match self {
            ResolveError::InvalidFormat(_) => DiagnosticRule::InvalidHydraParameter,
            ResolveError::UnresolvedModule(_) => DiagnosticRule::UnresolvedImport,
            ResolveError::UnresolvedSymbol { .. } => DiagnosticRule::UnresolvedReference,
        }
    }
}

fn target_format_hint(
    db: &dyn ty_python_semantic::Db,
    target: TargetString<'_>,
    python_config: PythonConfig,
) -> String {
    let name = target.value(db);
    if is_builtin_symbol(db, name, resolver_environment(db, python_config)) {
        format!("'{name}' is a Python builtin; use '{BUILTINS_MODULE}.{name}'")
    } else {
        "Expected format: 'module.path.SymbolName'".to_string()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ide::diagnostics::test_support::{build_hydra_object, test_env};
    use crate::python::test_support::get_simple_test_dir;

    // ==================== ResolveError::rule tests ====================

    #[test]
    fn test_resolve_error_rule_invalid_format() {
        assert_eq!(
            ResolveError::InvalidFormat("Foo".to_string()).rule(),
            DiagnosticRule::InvalidHydraParameter
        );
    }

    #[test]
    fn test_resolve_error_rule_unresolved_module() {
        assert_eq!(
            ResolveError::UnresolvedModule("no_such".to_string()).rule(),
            DiagnosticRule::UnresolvedImport
        );
    }

    #[test]
    fn test_resolve_error_rule_other() {
        assert_eq!(
            ResolveError::UnresolvedSymbol {
                module: "m".to_string(),
                symbol: "X".to_string(),
            }
            .rule(),
            DiagnosticRule::UnresolvedReference
        );
    }

    // ==================== validate_target tests ====================

    /// The diagnostics `validate_target` reports for `target`, resolved
    /// against the `simple` fixture workspace.
    fn target_diagnostics(target: &str) -> Vec<Diagnostic> {
        let value_start = 10 + "_target_:".len() as u32 + 1;
        let hydra_obj = build_hydra_object(target, Vec::new(), 0, 10, value_start, false);
        let (db, config) = test_env(Some(&get_simple_test_dir()));
        validate_target(&db, &hydra_obj, &HashSet::new(), config).0
    }

    /// Assert `diagnostics` is one error with code `rule` whose message
    /// contains `text`.
    fn assert_one_error(diagnostics: &[Diagnostic], rule: &str, text: &str) {
        assert_eq!(diagnostics.len(), 1, "got {diagnostics:?}");
        assert!(
            diagnostics[0].message.contains(text),
            "Got message: {}",
            diagnostics[0].message
        );
        assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(
            diagnostics[0].code,
            Some(tower_lsp::lsp_types::NumberOrString::String(
                rule.to_string()
            ))
        );
    }

    #[test]
    fn test_validate_target_invalid_format() {
        assert_one_error(
            &target_diagnostics("InvalidTarget"),
            "invalid-hydra-parameter",
            "Invalid _target_ format",
        );
    }

    #[test]
    fn an_interpolated_target_is_not_resolved() {
        for target in ["${x}", "pkg.${name}"] {
            assert_eq!(target_diagnostics(target), [], "{target}");
        }
    }

    #[test]
    fn test_validate_target_module_not_found() {
        assert_one_error(
            &target_diagnostics("nonexistent.module.Class"),
            "unresolved-import",
            "Could not resolve module",
        );
    }

    #[test]
    fn test_validate_target_symbol_not_found() {
        assert_one_error(
            &target_diagnostics("my_module.NonExistentClass"),
            "unresolved-reference",
            "Symbol 'NonExistentClass' not found in module 'my_module'",
        );
    }

    /// The `missing-value` rule reports a MISSING `_target_`, which is not resolved.
    #[test]
    fn test_validate_target_missing() {
        let value_start = 10 + "_target_:".len() as u32 + 1;
        let hydra_obj = build_hydra_object("???", Vec::new(), 0, 10, value_start, false);
        let (db, config) = test_env(Some(&get_simple_test_dir()));
        let (diagnostics, info) = validate_target(&db, &hydra_obj, &HashSet::new(), config);
        assert!(diagnostics.is_empty(), "got {diagnostics:?}");
        assert!(info.is_none());
    }

    #[test]
    fn test_validate_target_valid_class() {
        let diagnostics = target_diagnostics("my_module.ClassWithInit");
        assert!(diagnostics.is_empty(), "got {diagnostics:?}");
    }

    #[test]
    fn test_validate_target_valid_function() {
        let diagnostics = target_diagnostics("my_module.simple_function");
        assert!(diagnostics.is_empty(), "got {diagnostics:?}");
    }
}
