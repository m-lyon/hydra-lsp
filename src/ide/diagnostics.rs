//! The diagnostics for a parsed Hydra YAML document.

mod argument_types;
mod composed;
mod context;
mod hydra_keywords;
mod interpolations;
mod launch;
mod missing_values;
mod parameters;
pub(crate) mod report;
mod target;
mod unresolved_default;

use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

use crate::context::FileStatus;
use crate::python::model::DefinitionInfo;

use crate::python::call_check::{DocumentCallChecks, call_checks};
use crate::python::environment::PythonConfig;
use crate::rules::{DiagnosticRule, RuleSeverities};
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{
    ContextDirectives, HydraObject, InstantiateDefaults, ParsedContent, inline_suppressions,
};
use argument_types::argument_type_diagnostics;
pub use composed::Place;
pub(crate) use composed::composed_object;
use context::context_diagnostics;
pub use context::{DocumentContexts, DocumentLaunches, document_file_contexts};
pub(crate) use context::{EditorLaunches, OpenLaunches, document_key, shown_path};
use hydra_keywords::{validate_hydra_keywords, validate_instantiate_directives};
use interpolations::unsupported_resolvers;
pub(crate) use launch::launch_label;
use launch::rule_of;
pub use launch::{LaunchCheck, LaunchDiagnostic, check_launch, label_disagreements};
use missing_values::missing_value_diagnostics;
use parameters::validate_parameters;
pub use parameters::{matching_overloads, narrow_overloads};
use target::validate_target;
pub use unresolved_default::UnresolvedDefault;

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

/// Parse the document in `doc` and return its diagnostics, each at the
/// severity `rule_levels` sets for its rule.
///
/// Returns `Err` with the parse error message when `doc` does not parse.
pub fn validate_document(
    db: &dyn ty_python_semantic::Db,
    doc: Document,
    rule_levels: &RuleSeverities,
    defaults: InstantiateDefaults,
    python_config: PythonConfig,
) -> Result<Vec<Diagnostic>, String> {
    validate_document_in_contexts(
        db,
        doc,
        rule_levels,
        defaults,
        python_config,
        None,
        &DocumentLaunches::default(),
    )
}

/// [`validate_document`], with the diagnostics of the contexts the document runs in when
/// `document` gives them, and those of the `launches` that load it.
pub fn validate_document_in_contexts(
    db: &dyn ty_python_semantic::Db,
    doc: Document,
    rule_levels: &RuleSeverities,
    defaults: InstantiateDefaults,
    python_config: PythonConfig,
    document: Option<&DocumentContexts<'_>>,
    launches: &DocumentLaunches,
) -> Result<Vec<Diagnostic>, String> {
    let parsed = parsed_yaml(db, doc);
    let parsed_content = parsed.result().map_err(str::to_owned)?;
    let rule = DiagnosticRule::InvalidArgumentType;
    let checks = (!rule_levels.is_off(rule) && !parsed_content.file_suppressions.contains(&rule))
        .then(|| call_checks(db, doc, python_config, defaults));
    let mut diagnostics = validate_parsed_content(
        db,
        parsed_content,
        rule_levels,
        python_config,
        checks.as_ref(),
        launches,
    );
    let is_fragment = match document {
        Some(document) => document.contexts.status == FileStatus::Fragment,
        None => parsed_content.context_directives.fragment.is_some(),
    };
    let has_rejected_call = document.is_some_and(|document| document.contexts.has_rejected_call);
    // The launch that Hydra rejects can be the one that supplies the argument or the value.
    if is_fragment || launches.rejected || has_rejected_call {
        diagnostics.retain(|found| {
            !matches!(
                rule_of(found),
                Some(DiagnosticRule::MissingArgument | DiagnosticRule::MissingValue)
            )
        });
    }
    let suppressions = suppressed_rules(parsed_content, rule_levels);
    if !launches.is_composed
        && !launches.can_change
        && !suppressions.contains(&DiagnosticRule::UnsupportedResolver)
    {
        diagnostics.extend(unsupported_resolvers(db, doc));
    }
    if let Some(document) = document {
        diagnostics.extend(context_diagnostics(
            db,
            python_config,
            doc,
            parsed_content,
            document,
            &suppressions,
        ));
    }
    diagnostics.extend(launches.diagnostics.iter().cloned());
    let runnable = document.is_some_and(|document| document.contexts.is_runnable());
    let rule = DiagnosticRule::NoRuntimeContext;
    if !runnable
        && !launches.loaded
        && !launches.can_change
        && !has_rejected_call
        && parsed_content.context_directives == ContextDirectives::default()
        && !suppressions.contains(&rule)
        && let Some(defaults) = &parsed_content.defaults
    {
        let range = defaults.key_range;
        let ignored = doc
            .text(db)
            .lines()
            .nth(range.start.line as usize)
            .is_some_and(|line| inline_suppressions(line).contains(&rule));
        if !ignored {
            let mut message = "No runtime context: the defaults list is not checked".to_string();
            if let Some(document) = document
                && let [skipped, others @ ..] = document.contexts.skipped_calls.as_slice()
            {
                message = format!("{message}. {skipped}");
                match others.len() {
                    0 => {}
                    1 => message.push_str(". 1 other call is skipped"),
                    count => message.push_str(&format!(". {count} other calls are skipped")),
                }
            }
            diagnostics.push(diagnostic_in(
                range,
                rule.default_severity(),
                Some(rule),
                message,
            ));
        }
    }
    sort_and_deduplicate(&mut diagnostics);
    Ok(rule_levels.apply(diagnostics))
}

/// The rules the file's header and `rule_levels` turn off.
fn suppressed_rules(
    parsed_content: &ParsedContent,
    rule_levels: &RuleSeverities,
) -> HashSet<DiagnosticRule> {
    parsed_content
        .file_suppressions
        .iter()
        .copied()
        .chain(rule_levels.off_rules())
        .collect()
}

/// The sort is stable, so diagnostics at the same position keep their emission order.
fn sort_by_position(diagnostics: &mut [Diagnostic]) {
    diagnostics.sort_by_key(|d| (d.range.start.line, d.range.start.character));
}

/// Sort by position, and keep one of the diagnostics with the same range and message.
pub fn sort_and_deduplicate(diagnostics: &mut Vec<Diagnostic>) {
    sort_by_position(diagnostics);
    let mut seen = HashSet::new();
    diagnostics.retain(|d| seen.insert((format!("{:?}", d.range), d.message.clone())));
}

fn target_position(object: &HydraObject) -> (u32, u32) {
    (object.target.line, object.target.key_start)
}

/// The argument type, key and positional diagnostics of the node at `index` of `objects`.
fn argument_diagnostics(
    objects: &[HydraObject],
    index: usize,
    definition_info: Option<&DefinitionInfo>,
    call_checks: Option<&DocumentCallChecks>,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let target = &objects[index];
    let mut diagnostics = Vec::new();
    if let Some(check) = call_checks.and_then(|checks| checks.get(index)) {
        let keys_match_an_overload = definition_info.is_some_and(|info| {
            info.call_signature().is_some_and(|signature| {
                !matching_overloads(target, signature, info.implicit_param()).is_empty()
            })
        });
        diagnostics.extend(argument_type_diagnostics(
            target,
            objects,
            check,
            keys_match_an_overload,
            suppressions,
        ));
    }
    if let Some(info) = definition_info
        && let Some((signature, display_name)) = info.checked_call()
    {
        diagnostics.extend(validate_parameters(
            target,
            signature,
            &display_name,
            info.implicit_param(),
            suppressions,
        ));
    }
    diagnostics
}

/// Validate all targets in a document.
///
/// The rules `rule_levels` turns off are unioned with the file's own
/// suppressions so the caller can inject globally-disabled rules (e.g. from
/// user settings) without mutating the cached `ParsedContent`. Diagnostics keep
/// their built-in severity: [`validate_document`] applies the configured ones.
///
/// `call_checks`, from [`call_checks`](crate::python::call_check::call_checks) for the
/// same document, adds the argument type diagnostics. The argument rules skip the nodes
/// that the `launches` cover, and every node when a launch that covers it can still be found.
pub(crate) fn validate_parsed_content(
    db: &dyn ty_python_semantic::Db,
    parsed_content: &ParsedContent,
    rule_levels: &RuleSeverities,
    python_config: PythonConfig,
    call_checks: Option<&DocumentCallChecks>,
    launches: &DocumentLaunches,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    let suppressions = suppressed_rules(parsed_content, rule_levels);

    diagnostics.extend(validate_instantiate_directives(
        &parsed_content.instantiate_directives,
        &suppressions,
    ));

    for (index, target) in parsed_content.hydra_objects.iter().enumerate() {
        let (target_diagnostics, definition_info) =
            validate_target(db, target, &suppressions, python_config);
        diagnostics.extend(target_diagnostics);
        let checked_in_launch =
            launches.can_change || launches.composed.contains(&target_position(target));
        if !checked_in_launch {
            diagnostics.extend(argument_diagnostics(
                &parsed_content.hydra_objects,
                index,
                definition_info.as_ref(),
                call_checks,
                &suppressions,
            ));
        }
        diagnostics.extend(validate_hydra_keywords(target, &suppressions));
        if !checked_in_launch {
            diagnostics.extend(missing_value_diagnostics(target, &suppressions));
        }
    }

    sort_by_position(&mut diagnostics);

    diagnostics
}

/// Builders shared by the diagnostics tests.
#[cfg(test)]
mod test_support {
    use std::collections::HashSet;
    use std::path::Path;

    use tower_lsp::lsp_types::Diagnostic;

    use crate::database::HydraDatabase;
    use crate::python::environment::PythonConfig;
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
            partial_unknown: false,
            recursive: None,
            convert: None,
            args: None,
            args_unknown: false,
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
            missing_values: Vec::new(),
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
    use crate::ide::diagnostics::test_support::{build_hydra_object, codes, make_param, test_env};
    use crate::python::test_support::get_simple_test_dir;
    use crate::yaml::{CONVERT_KEY, ConvertMode, HydraParameter, YamlValue};

    // ==================== validate_parsed_content tests ====================

    #[test]
    fn test_validate_parsed_content_multiple_targets() {
        let vs = 10 + "_target_:".len() as u32 + 1;
        let targets = vec![
            build_hydra_object("my_module.simple_function", Vec::new(), 0, 10, vs, false),
            build_hydra_object("InvalidTarget", Vec::new(), 2, 10, vs, false),
            build_hydra_object("nonexistent.Module", Vec::new(), 4, 10, vs, false),
        ];
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: targets,
            ..Default::default()
        };

        let resources_dir = get_simple_test_dir();
        let (db, config) = test_env(Some(&resources_dir));
        let diagnostics = validate_parsed_content(
            &db,
            &parsed_content,
            &RuleSeverities::default(),
            config,
            None,
            &DocumentLaunches::default(),
        );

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
                "    def __new__(cls, width: int):\n",
                "        pass\n",
            ),
        )
        .unwrap();

        let (db, config) = test_env(Some(dir.path()));
        let yaml = "m:\n  _target_: mod.Thing\n  width: wide\n  size: 1\n";
        let doc = Document::new(&db, yaml.to_string(), 0, None);
        let diagnostics = validate_document(
            &db,
            doc,
            &RuleSeverities::default(),
            InstantiateDefaults::default(),
            config,
        )
        .expect("the YAML parses");
        assert!(
            diagnostics.is_empty(),
            "`__new__` may not be the constructor Hydra calls, got: {:?}",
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
            ..Default::default()
        };

        let (db, config) = test_env(Some(dir.path()));
        let diagnostics = validate_parsed_content(
            &db,
            &parsed_content,
            &RuleSeverities::default(),
            config,
            None,
            &DocumentLaunches::default(),
        );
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
            ..Default::default()
        };

        let resources_dir = get_simple_test_dir();
        let (db, config) = test_env(Some(&resources_dir));
        let diagnostics = validate_parsed_content(
            &db,
            &parsed_content,
            &RuleSeverities::default(),
            config,
            None,
            &DocumentLaunches::default(),
        );

        assert!(
            diagnostics.iter().any(|d| d.message.contains(CONVERT_KEY)),
            "got: {:?}",
            diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_validate_parsed_content_with_parameter_validation() {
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
            ..Default::default()
        };

        let resources_dir = get_simple_test_dir();
        let (db, config) = test_env(Some(&resources_dir));
        let diagnostics = validate_parsed_content(
            &db,
            &parsed_content,
            &RuleSeverities::default(),
            config,
            None,
            &DocumentLaunches::default(),
        );

        let missing_param_diag = diagnostics.iter().find(|d| {
            d.message.contains("Missing required parameter") && d.message.contains("name")
        });
        assert!(
            missing_param_diag.is_some(),
            "Should have missing parameter diagnostic for 'name'. Got diagnostics: {:?}",
            diagnostics
        );
    }

    /// A nested `_target_` mapping is validated as a node of its own, and its type is
    /// checked against the parent's parameter.
    #[test]
    fn test_validate_nested_target() {
        let (db, config) = test_env(Some(&get_simple_test_dir()));
        let diagnose = |nested: &str| {
            let yaml = format!(
                "m:\n  _target_: my_module.function_with_params\n  arg1:\n{nested}  arg2: 2\n"
            );
            let doc = Document::new(&db, yaml, 0, None);
            let diagnostics = validate_document(
                &db,
                doc,
                &RuleSeverities::default(),
                InstantiateDefaults::default(),
                config,
            )
            .expect("the YAML parses");
            diagnostics
                .iter()
                .map(|d| format!("{}: {}", d.range.start.line, d.message))
                .collect::<Vec<_>>()
        };

        let valid = "    _target_: my_module.ClassWithInit\n    name: a\n";
        assert_eq!(diagnose(valid), Vec::<String>::new());

        let unknown_key = "    _target_: my_module.ClassWithInit\n    name: a\n    size: 1\n";
        assert_eq!(
            diagnose(unknown_key),
            ["5: Unknown parameter 'size' for 'ClassWithInit.__init__'"]
        );

        let wrong_type = "    _target_: my_module.ClassWithInit\n    name: 1\n";
        assert_eq!(
            diagnose(wrong_type),
            [
                "4: Invalid value for 'name' of 'ClassWithInit.__init__': expected 'str', \
                 found 'Literal[1]'"
            ]
        );
    }

    /// `???` is only a `missing-value` diagnostic: a MISSING `_target_` is not resolved or its
    /// arguments checked, and a MISSING argument has a type any parameter accepts.
    #[test]
    fn test_missing_values() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("mod.py"),
            "def f(a: int, b: list[int]) -> None: ...\n",
        )
        .unwrap();
        let (db, config) = test_env(Some(dir.path()));
        let diagnose = |yaml: &str| {
            let doc = Document::new(&db, format!("# hydrust: convert[all]\n{yaml}"), 0, None);
            let diagnostics = validate_document(
                &db,
                doc,
                &RuleSeverities::default(),
                InstantiateDefaults::default(),
                config,
            )
            .expect("the YAML parses");
            diagnostics
                .iter()
                .zip(codes(&diagnostics))
                .map(|(d, code)| format!("{}: {code}", d.range.start.line))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            diagnose("m:\n  _target_: ???\n  a: x\n  unknown: 1\n"),
            ["2: missing-value"]
        );
        assert_eq!(
            diagnose("m:\n  _target_: mod.f\n  a: ???\n  b: [1, ???]\n"),
            ["3: missing-value", "4: missing-value"]
        );
        assert_eq!(
            diagnose("m:\n  _target_: mod.f\n  _partial_: true\n  a: ???\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn test_validate_parsed_content_with_file_suppression() {
        let vs = 10 + "_target_:".len() as u32 + 1;
        let hydra_object = build_hydra_object("InvalidTarget", Vec::new(), 2, 10, vs, false);
        let mut file_suppressions = HashSet::new();
        file_suppressions.insert(DiagnosticRule::InvalidHydraParameter);
        let targets = vec![hydra_object];
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: targets,
            file_suppressions,
            ..Default::default()
        };

        let (db, config) = test_env(None);
        let diagnostics = validate_parsed_content(
            &db,
            &parsed_content,
            &RuleSeverities::default(),
            config,
            None,
            &DocumentLaunches::default(),
        );

        assert!(
            diagnostics.is_empty(),
            "Should have no diagnostics when rule is file-suppressed, but got: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_validate_parsed_content_with_inline_suppression_on_target() {
        let vs = 10 + "_target_:".len() as u32 + 1;
        let mut hydra_object = build_hydra_object("InvalidTarget", Vec::new(), 2, 10, vs, false);
        hydra_object
            .suppressed_rules
            .insert(DiagnosticRule::InvalidHydraParameter);
        let targets = vec![hydra_object];
        let parsed_content: ParsedContent = ParsedContent {
            hydra_objects: targets,
            ..Default::default()
        };

        let (db, config) = test_env(None);
        let diagnostics = validate_parsed_content(
            &db,
            &parsed_content,
            &RuleSeverities::default(),
            config,
            None,
            &DocumentLaunches::default(),
        );

        assert!(
            diagnostics.is_empty(),
            "Should have no diagnostics when rule is inline-suppressed on target, but got: {:?}",
            diagnostics
        );
    }
}
