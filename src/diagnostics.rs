//! The diagnostics for a parsed Hydra YAML document.

mod argument_types;
mod hydra_keywords;
mod parameters;
mod target;

use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

use crate::python::cache::PythonConfig;
use crate::python::call_check::DocumentCallChecks;
use crate::python::model::DefinitionInfo;
use crate::rules::DiagnosticRule;
use crate::yaml::ParsedContent;
use argument_types::argument_type_diagnostics;
use hydra_keywords::{validate_hydra_keywords, validate_instantiate_directives};
use parameters::validate_parameters;
pub use parameters::{matching_overloads, narrow_overloads};
use target::validate_target;

pub(crate) const DIAGNOSTIC_SOURCE: &str = "hydrust";

pub(crate) fn create_diagnostic(
    line: u32,
    start_char: u32,
    end_char: u32,
    severity: DiagnosticSeverity,
    code: Option<DiagnosticRule>,
    message: String,
) -> Diagnostic {
    diagnostic_in(
        Range::new(
            Position::new(line, start_char),
            Position::new(line, end_char),
        ),
        severity,
        code,
        message,
    )
}

fn diagnostic_in(
    range: Range,
    severity: DiagnosticSeverity,
    code: Option<DiagnosticRule>,
    message: String,
) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(severity),
        code: code.map(|c| tower_lsp::lsp_types::NumberOrString::String(c.to_string())),
        source: Some(DIAGNOSTIC_SOURCE.to_string()),
        message,
        ..Default::default()
    }
}

/// Validate all targets in a document.
///
/// Takes a salsa database and `PythonConfig` so target resolution shares the
/// resolved_definition LRU with the rest of the LSP.
///
/// `disabled_rules` is unioned with the file's own suppressions so the
/// caller can inject globally-disabled rules (e.g. from user settings) without
/// mutating the cached `ParsedContent`.
///
/// `call_checks`, from [`call_checks`](crate::python::call_check::call_checks) for the
/// same document, adds the argument type diagnostics.
pub fn validate_document(
    db: &dyn ty_python_semantic::Db,
    parsed_content: &ParsedContent,
    disabled_rules: &HashSet<DiagnosticRule>,
    python_config: PythonConfig,
    call_checks: Option<&DocumentCallChecks>,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    let suppressions: HashSet<DiagnosticRule> = if disabled_rules.is_empty() {
        parsed_content.file_suppressions.clone()
    } else {
        parsed_content
            .file_suppressions
            .iter()
            .copied()
            .chain(disabled_rules.iter().copied())
            .collect()
    };

    diagnostics.extend(validate_instantiate_directives(
        &parsed_content.instantiate_directives,
        &suppressions,
    ));

    for (index, target) in parsed_content.hydra_objects.iter().enumerate() {
        let (target_diagnostics, definition_info) =
            validate_target(db, target, &suppressions, python_config);
        diagnostics.extend(target_diagnostics);

        if let Some(check) = call_checks.and_then(|checks| checks.get(index)) {
            let keys_match_an_overload = definition_info.as_ref().is_some_and(|info| {
                info.call_signature().is_some_and(|signature| {
                    !matching_overloads(target, signature, info.implicit_param()).is_empty()
                })
            });
            diagnostics.extend(argument_type_diagnostics(
                target,
                &parsed_content.hydra_objects,
                check,
                keys_match_an_overload,
                &suppressions,
            ));
        }

        // Try to resolve the target and validate parameters. `None` here means
        // there is nothing sound to validate against.
        let callable = definition_info.as_ref().and_then(|definition_info| {
            // A class with no constructor has no parameters to check.
            let signature = definition_info.call_signature()?;
            let display_name = match definition_info {
                DefinitionInfo::Class(class_info) if class_info.constructor_is_uncertain() => {
                    return None;
                }
                DefinitionInfo::Class(class_info) => {
                    format!("{}.{}", class_info.name, signature.name)
                }
                DefinitionInfo::Function(_) | DefinitionInfo::Method(_) => signature.name.clone(),
            };
            Some((signature, display_name, definition_info.implicit_param()))
        });

        if let Some((signature, display_name, implicit_param)) = callable {
            let parameter_diagnostics = validate_parameters(
                target,
                signature,
                &display_name,
                implicit_param,
                &suppressions,
            );
            diagnostics.extend(parameter_diagnostics);
        }
        // If Python analysis fails, we've already added a basic validation diagnostic above

        // Validate Hydra keyword values
        let keyword_diagnostics = validate_hydra_keywords(target, &suppressions);
        diagnostics.extend(keyword_diagnostics);
    }

    // Sort all diagnostics by position for consistent ordering. The sort is
    // stable, so diagnostics at the same position keep their emission order.
    diagnostics.sort_by_key(|d| (d.range.start.line, d.range.start.character));

    diagnostics
}

/// Builders shared by the diagnostics tests.
#[cfg(test)]
mod test_support {
    use std::collections::HashSet;
    use std::path::Path;

    use tower_lsp::lsp_types::Diagnostic;

    use crate::database::HydraDatabase;
    use crate::python::cache::PythonConfig;
    use crate::python::test_support::{filesystem_root, system_path, test_db};
    use crate::yaml::{ArgKind, ConfigValue, HydraObject, HydraParameter, Parameter, YamlValue};

    /// Build a fresh salsa db + PythonConfig for tests. Uses `HydraDatabase`
    /// (not `TestDb`) so analyzer file reads can hit the real workspace files.
    pub(super) fn test_env(workspace_root: Option<&Path>) -> (HydraDatabase, PythonConfig) {
        let db = test_db();
        let workspace = workspace_root.map_or_else(filesystem_root, system_path);
        let config = PythonConfig::frozen(&db, workspace, None);
        (db, config)
    }

    /// Helper to create a HydraObject with default suppression fields.
    pub(super) fn build_hydra_object(
        value: &str,
        parameters: Vec<Parameter>,
        line: u32,
        key_start: u32,
        value_start: u32,
        is_partial: bool,
    ) -> HydraObject {
        HydraObject {
            target: HydraParameter {
                value: value.to_string(),
                line,
                invalid: false,
                key_start,
                value_start,
                value_end: value_start + value.len() as u32,
            },
            parameters,
            suppressed_rules: HashSet::new(),
            partial: if is_partial {
                Some(HydraParameter {
                    value: true,
                    line: 0,
                    invalid: false,
                    key_start: 0,
                    value_start: 0,
                    value_end: 0,
                })
            } else {
                None
            },
            recursive: None,
            convert: None,
            args: None,
            instantiate_options: Default::default(),
        }
    }

    /// Helper to create a keyword Parameter with default suppression fields.
    pub(super) fn make_param(key: &str, value: YamlValue, line: u32) -> Parameter {
        Parameter {
            kind: ArgKind::Keyword {
                key: key.to_string(),
                key_start: 0,
            },
            value,
            config: ConfigValue::Other,
            line,
            value_range: Default::default(),
            suppressed_rules: HashSet::new(),
        }
    }

    /// Codes of the diagnostics produced, for readable assertions.
    pub(super) fn codes(diagnostics: &[Diagnostic]) -> Vec<String> {
        diagnostics
            .iter()
            .map(|d| match &d.code {
                Some(tower_lsp::lsp_types::NumberOrString::String(c)) => c.clone(),
                _ => "none".to_string(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::test_support::{build_hydra_object, codes, make_param, test_env};
    use crate::python::test_support::get_simple_test_dir;
    use crate::yaml::{CONVERT_KEY, ConvertMode, HydraParameter, YamlValue};
    use hashlink::LinkedHashMap;
    use std::collections::HashMap;

    // ==================== validate_document tests ====================

    #[test]
    fn test_validate_document_multiple_targets() {
        let vs = 10 + "_target_:".len() as u32 + 1;
        let targets = vec![
            build_hydra_object("my_module.simple_function", Vec::new(), 0, 10, vs, false),
            build_hydra_object("InvalidTarget", Vec::new(), 2, 10, vs, false),
            build_hydra_object("nonexistent.Module", Vec::new(), 4, 10, vs, false),
        ];
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: targets,
            target_line_map: HashMap::new(),
            param_line_map: HashMap::new(),
            file_suppressions: HashSet::new(),
            instantiate_directives: Default::default(),
        };

        let resources_dir = get_simple_test_dir();
        let (db, config) = test_env(Some(&resources_dir));
        let diagnostics = validate_document(&db, &parsed_content, &HashSet::new(), config, None);

        // Should have at least 2 errors (invalid format and module not found)
        let errors: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert!(errors.len() >= 2, "Should have at least 2 errors");

        // Diagnostics should be sorted by line number
        for i in 1..diagnostics.len() {
            assert!(
                diagnostics[i - 1].range.start.line <= diagnostics[i].range.start.line,
                "Diagnostics should be sorted by line"
            );
        }
    }

    /// The behaviour `constructor_is_uncertain` exists for: when `__new__` only
    /// stood in because part of the MRO is unreadable, arguments are not
    /// validated against it — the real `__init__` may be in the ancestor that is
    /// missing.
    #[test]
    fn test_uncertain_constructor_produces_no_argument_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("mod.py"),
            concat!(
                "from not_installed import Widget\n",
                "\n",
                "class Thing(Widget):\n",
                "    def __new__(cls):\n",
                "        pass\n",
            ),
        )
        .unwrap();

        let vs = 10 + "_target_:".len() as u32 + 1;
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: vec![build_hydra_object(
                "mod.Thing",
                vec![make_param("size", YamlValue::Integer(1), 1)],
                0,
                10,
                vs,
                false,
            )],
            target_line_map: HashMap::new(),
            param_line_map: HashMap::new(),
            file_suppressions: HashSet::new(),
            instantiate_directives: Default::default(),
        };

        let (db, config) = test_env(Some(dir.path()));
        let diagnostics = validate_document(&db, &parsed_content, &HashSet::new(), config, None);
        assert!(
            diagnostics.is_empty(),
            "`__new__(cls)` may not be the constructor Hydra calls, got: {:?}",
            diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    /// The same shape with a readable MRO: `__new__` is the constructor, and an
    /// argument it does not declare is reported.
    #[test]
    fn test_certain_constructor_is_validated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("mod.py"),
            concat!(
                "class Widget:\n",
                "    pass\n",
                "\n",
                "class Thing(Widget):\n",
                "    def __new__(cls):\n",
                "        pass\n",
            ),
        )
        .unwrap();

        let vs = 10 + "_target_:".len() as u32 + 1;
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: vec![build_hydra_object(
                "mod.Thing",
                vec![make_param("size", YamlValue::Integer(1), 1)],
                0,
                10,
                vs,
                false,
            )],
            target_line_map: HashMap::new(),
            param_line_map: HashMap::new(),
            file_suppressions: HashSet::new(),
            instantiate_directives: Default::default(),
        };

        let (db, config) = test_env(Some(dir.path()));
        let diagnostics = validate_document(&db, &parsed_content, &HashSet::new(), config, None);
        assert_eq!(
            codes(&diagnostics),
            vec![DiagnosticRule::UnknownArgument.as_code().to_string()],
        );
    }

    /// A target with no signature to validate against must not take the rest
    /// of the checks down with it: `_convert_` is still wrong regardless of
    /// what `SimpleClass`'s constructor looks like.
    #[test]
    fn test_hydra_keywords_validated_for_a_class_with_no_constructor() {
        let vs = 10 + "_target_:".len() as u32 + 1;
        let mut target = build_hydra_object("my_module.SimpleClass", Vec::new(), 0, 10, vs, false);
        target.convert = Some(HydraParameter {
            value: ConvertMode::None,
            line: 1,
            invalid: true,
            key_start: 2,
            value_start: 12,
            value_end: 20,
        });
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: vec![target],
            target_line_map: HashMap::new(),
            param_line_map: HashMap::new(),
            file_suppressions: HashSet::new(),
            instantiate_directives: Default::default(),
        };

        let resources_dir = get_simple_test_dir();
        let (db, config) = test_env(Some(&resources_dir));
        let diagnostics = validate_document(&db, &parsed_content, &HashSet::new(), config, None);

        assert!(
            diagnostics.iter().any(|d| d.message.contains(CONVERT_KEY)),
            "got: {:?}",
            diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_validate_document_with_parameter_validation() {
        let params = vec![make_param("value", YamlValue::Integer(42), 1)];
        let vs = 10 + "_target_:".len() as u32 + 1;
        let targets = vec![build_hydra_object(
            "my_module.ClassWithInit",
            params,
            0,
            10,
            vs,
            false,
        )];
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: targets,
            target_line_map: HashMap::new(),
            param_line_map: HashMap::new(),
            file_suppressions: HashSet::new(),
            instantiate_directives: Default::default(),
        };

        let resources_dir = get_simple_test_dir();
        let (db, config) = test_env(Some(&resources_dir));
        let diagnostics = validate_document(&db, &parsed_content, &HashSet::new(), config, None);

        let missing_param_diag = diagnostics.iter().find(|d| {
            d.message.contains("Missing required parameter") && d.message.contains("name")
        });
        assert!(
            missing_param_diag.is_some(),
            "Should have missing parameter diagnostic for 'name'. Got diagnostics: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_validate_nested_target_valid() {
        let mut mapping = LinkedHashMap::new();
        mapping.insert(
            "_target_".to_string(),
            YamlValue::String("test_module.SimpleClass".to_string()),
        );
        let params = vec![make_param("value", YamlValue::Mapping(mapping), 1)];
        let vs = 10 + "_target_:".len() as u32 + 1;
        let targets = vec![build_hydra_object(
            "my_module.function_with_params",
            params,
            0,
            10,
            vs,
            false,
        )];

        let resources_dir = get_simple_test_dir();
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: targets,
            target_line_map: HashMap::new(),
            param_line_map: HashMap::new(),
            file_suppressions: HashSet::new(),
            instantiate_directives: Default::default(),
        };

        let (db, config) = test_env(Some(&resources_dir));
        let diagnostics = validate_document(&db, &parsed_content, &HashSet::new(), config, None);

        assert!(
            !diagnostics
                .iter()
                .any(|d| d.message.contains("Cannot resolve module")),
            "Should not have module not found error"
        );
        assert!(
            !diagnostics
                .iter()
                .any(|d| d.message.contains("Symbol") && d.message.contains("not found")),
            "Should not have symbol not found error"
        );
    }

    #[test]
    fn test_validate_document_with_file_suppression() {
        let vs = 10 + "_target_:".len() as u32 + 1;
        let hydra_object = build_hydra_object("InvalidTarget", Vec::new(), 2, 10, vs, false);
        let mut file_suppressions = HashSet::new();
        file_suppressions.insert(DiagnosticRule::InvalidHydraParameter);
        let targets = vec![hydra_object];
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: targets,
            target_line_map: HashMap::new(),
            param_line_map: HashMap::new(),
            file_suppressions,
            instantiate_directives: Default::default(),
        };

        let (db, config) = test_env(None);
        let diagnostics = validate_document(&db, &parsed_content, &HashSet::new(), config, None);

        assert!(
            diagnostics.is_empty(),
            "Should have no diagnostics when rule is file-suppressed, but got: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_validate_document_with_inline_suppression_on_target() {
        let vs = 10 + "_target_:".len() as u32 + 1;
        let mut hydra_object = build_hydra_object("InvalidTarget", Vec::new(), 2, 10, vs, false);
        hydra_object
            .suppressed_rules
            .insert(DiagnosticRule::InvalidHydraParameter);
        let targets = vec![hydra_object];
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: targets,
            target_line_map: HashMap::new(),
            param_line_map: HashMap::new(),
            file_suppressions: HashSet::new(),
            instantiate_directives: Default::default(),
        };

        let (db, config) = test_env(None);
        let diagnostics = validate_document(&db, &parsed_content, &HashSet::new(), config, None);

        assert!(
            diagnostics.is_empty(),
            "Should have no diagnostics when rule is inline-suppressed on target, but got: {:?}",
            diagnostics
        );
    }
}
