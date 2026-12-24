use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};

use super::{create_diagnostic, diagnostic_in};
use crate::python::model::{DefinitionInfo, FunctionSignature, ParameterInfo, ParameterKind};
use crate::rules::DiagnosticRule;
use crate::yaml::{ARGS_KEY, ArgKind, HydraObject, Parameter, utf16_len};

struct KeywordArg<'a> {
    param: &'a Parameter,
    key: &'a str,
    key_start: u32,
}

/// How a node's keys and `_args_` bind to a signature's parameters. Argument
/// types are checked by ty instead, in [`crate::python::call_check`].
struct ArgumentBinding<'a> {
    hydra_obj: &'a HydraObject,
    display_name: &'a str,
    suppressions: &'a HashSet<DiagnosticRule>,
    params: Vec<&'a ParameterInfo>,
    has_var_positional: bool,
    has_var_keyword: bool,
    keywords: Vec<KeywordArg<'a>>,
    num_positional_args: usize,
}

impl<'a> ArgumentBinding<'a> {
    fn new(
        hydra_obj: &'a HydraObject,
        signature: &'a FunctionSignature,
        display_name: &'a str,
        implicit_param: Option<&str>,
        suppressions: &'a HashSet<DiagnosticRule>,
    ) -> Self {
        let has_kind = |kind| signature.parameters.iter().any(|p| p.kind == kind);
        let keywords = hydra_obj
            .parameters
            .iter()
            .filter_map(|param| match &param.kind {
                ArgKind::Keyword { key, key_start } => Some(KeywordArg {
                    param,
                    key,
                    key_start: *key_start,
                }),
                ArgKind::Positional => None,
            })
            .collect();
        ArgumentBinding {
            hydra_obj,
            display_name,
            suppressions,
            params: signature
                .parameters
                .iter()
                .filter(|p| Some(p.name.as_str()) != implicit_param)
                .collect(),
            has_var_positional: has_kind(ParameterKind::VarPositional),
            has_var_keyword: has_kind(ParameterKind::VarKeyword),
            keywords,
            num_positional_args: hydra_obj
                .parameters
                .iter()
                .filter(|p| p.is_positional())
                .count(),
        }
    }

    /// Whether `rule` is off for the whole file or this node.
    fn rule_suppressed(&self, rule: DiagnosticRule) -> bool {
        self.hydra_obj.rule_suppressed(rule, self.suppressions)
    }

    /// Whether `rule` is off for `arg`, which may also suppress it itself.
    fn suppressed_at(&self, rule: DiagnosticRule, arg: &KeywordArg) -> bool {
        self.rule_suppressed(rule) || arg.param.suppressed_rules.contains(&rule)
    }

    /// A diagnostic on `arg`'s key.
    fn at_key(
        &self,
        arg: &KeywordArg,
        severity: DiagnosticSeverity,
        rule: Option<DiagnosticRule>,
        message: String,
    ) -> Diagnostic {
        create_diagnostic(
            arg.param.line,
            arg.key_start,
            arg.key_start + utf16_len(arg.key),
            severity,
            rule,
            message,
        )
    }

    /// The named parameter `name`, if the signature has one a keyword can
    /// match (`*args` and `**kwargs` are not matched by name).
    fn named(&self, name: &str) -> Option<&'a ParameterInfo> {
        self.params
            .iter()
            .copied()
            .find(|p| p.name == name && !p.is_variadic())
    }

    /// The parameters `_args_` entries can fill, in order.
    fn positional_params(&self) -> impl Iterator<Item = &'a ParameterInfo> + '_ {
        self.params
            .iter()
            .copied()
            .filter(|p| p.binds_positionally())
    }

    /// The parameters the `_args_` entries actually fill.
    fn positionally_covered(&self) -> impl Iterator<Item = &'a ParameterInfo> + '_ {
        self.positional_params().take(self.num_positional_args)
    }

    fn is_positionally_covered(&self, name: &str) -> bool {
        self.positionally_covered().any(|p| p.name == name)
    }

    fn has_keyword(&self, name: &str) -> bool {
        self.keywords.iter().any(|arg| arg.key == name)
    }
}

/// Validate parameters against a function signature.
///
/// `implicit_param` is the name of the implicit first parameter (e.g. `self` / `cls`)
/// that should be excluded from validation. Pass `None` for plain functions and
/// static methods. `missing_argument_rule` is the rule that reports a missing argument.
pub(super) fn validate_parameters(
    hydra_obj: &HydraObject,
    signature: &FunctionSignature,
    display_name: &str,
    implicit_param: Option<&str>,
    suppressions: &HashSet<DiagnosticRule>,
    missing_argument_rule: DiagnosticRule,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // An overloaded symbol is only represented here by its first declaration,
    // so parameter validation is not correct.
    if signature.is_overloaded {
        return diagnostics;
    }

    let binding = ArgumentBinding::new(
        hydra_obj,
        signature,
        display_name,
        implicit_param,
        suppressions,
    );
    check_positional_only_keywords(&binding, &mut diagnostics);
    check_unknown_keywords(&binding, &mut diagnostics);
    check_missing_arguments(&binding, missing_argument_rule, &mut diagnostics);
    check_already_assigned(&binding, &mut diagnostics);
    check_too_many_positional(&binding, &mut diagnostics);
    diagnostics
}

fn check_positional_only_keywords(binding: &ArgumentBinding, diagnostics: &mut Vec<Diagnostic>) {
    if binding.has_var_keyword {
        return;
    }
    let rule = DiagnosticRule::PositionalOnlyParameter;
    for arg in &binding.keywords {
        let positional_only = binding
            .named(arg.key)
            .is_some_and(|p| p.kind == ParameterKind::PositionalOnly);
        if positional_only && !binding.suppressed_at(rule, arg) {
            diagnostics.push(binding.at_key(
                arg,
                DiagnosticSeverity::ERROR,
                Some(rule),
                format!(
                    "Parameter '{}' of '{}' is positional-only; pass it via {}",
                    arg.key, binding.display_name, ARGS_KEY
                ),
            ));
        }
    }
}

fn check_unknown_keywords(binding: &ArgumentBinding, diagnostics: &mut Vec<Diagnostic>) {
    let rule = DiagnosticRule::UnknownArgument;
    let kwargs_rule = DiagnosticRule::KwargsArgument;
    let mut hinted = HashSet::new();
    for arg in &binding.keywords {
        if binding.named(arg.key).is_some() {
            continue;
        }
        if !binding.has_var_keyword {
            if !binding.suppressed_at(rule, arg) {
                diagnostics.push(binding.at_key(
                    arg,
                    DiagnosticSeverity::ERROR,
                    Some(rule),
                    format!(
                        "Unknown parameter '{}' for '{}'",
                        arg.key, binding.display_name
                    ),
                ));
            }
        } else if hinted.insert(arg.key) && !binding.suppressed_at(kwargs_rule, arg) {
            diagnostics.push(binding.at_key(
                arg,
                DiagnosticSeverity::HINT,
                Some(kwargs_rule),
                format!("Parameter '{}' will be passed via **kwargs", arg.key),
            ));
        }
    }
}

fn check_missing_arguments(
    binding: &ArgumentBinding,
    rule: DiagnosticRule,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if binding.hydra_obj.is_partial() || binding.rule_suppressed(rule) {
        return;
    }
    for param in &binding.params {
        let positional_only = param.kind == ParameterKind::PositionalOnly;
        let accounted_for_by_keyword =
            binding.has_keyword(&param.name) && !(positional_only && binding.has_var_keyword);

        if param.is_required()
            && !accounted_for_by_keyword
            && !binding.is_positionally_covered(&param.name)
        {
            let message = if positional_only {
                format!(
                    "Missing required positional-only parameter '{}' for '{}'; pass it via {}",
                    param.name, binding.display_name, ARGS_KEY
                )
            } else {
                format!(
                    "Missing required parameter '{}' for '{}'",
                    param.name, binding.display_name
                )
            };
            diagnostics.push(diagnostic_in(
                binding.hydra_obj.target_range(),
                rule.default_severity(),
                Some(rule),
                message,
            ));
        }
    }
}

fn check_already_assigned(binding: &ArgumentBinding, diagnostics: &mut Vec<Diagnostic>) {
    let rule = DiagnosticRule::ParameterAlreadyAssigned;
    let mut seen = HashSet::new();
    for arg in &binding.keywords {
        if !seen.insert(arg.key) {
            continue;
        }
        let assigned_twice = binding
            .positionally_covered()
            .any(|p| p.name == arg.key && p.kind != ParameterKind::PositionalOnly);
        if assigned_twice && !binding.suppressed_at(rule, arg) {
            diagnostics.push(binding.at_key(
                arg,
                DiagnosticSeverity::ERROR,
                Some(rule),
                format!(
                    "'{}' got multiple values for argument '{}' (already provided positionally via _args_)",
                    binding.display_name, arg.key
                ),
            ));
        }
    }
}

fn check_too_many_positional(binding: &ArgumentBinding, diagnostics: &mut Vec<Diagnostic>) {
    let rule = DiagnosticRule::TooManyPositionalArguments;
    let capacity = binding.positional_params().count();
    if binding.num_positional_args > capacity
        && !binding.has_var_positional
        && !binding.rule_suppressed(rule)
        && let Some(ref hp) = binding.hydra_obj.args
    {
        diagnostics.push(create_diagnostic(
            hp.line,
            hp.key_start,
            hp.key_start + ARGS_KEY.len() as u32,
            DiagnosticSeverity::ERROR,
            Some(rule),
            format!(
                "'{}' takes {} positional argument(s) but {} were given via _args_",
                binding.display_name, capacity, binding.num_positional_args
            ),
        ));
    }
}

/// Whether `signature` accepts the arguments `hydra_obj` passes: its keys,
/// its `_args_` count and, unless it is `_partial_`, every required parameter.
fn accepts_arguments(
    hydra_obj: &HydraObject,
    signature: &FunctionSignature,
    implicit_param: Option<&str>,
) -> bool {
    validate_parameters(
        hydra_obj,
        signature,
        "",
        implicit_param,
        &HashSet::new(),
        DiagnosticRule::MissingArgument,
    )
    .iter()
    .all(|d| d.severity != Some(DiagnosticSeverity::ERROR))
}

/// The indices into `signature.overloads` of the overloads `hydra_obj`'s
/// arguments match, in source order.
pub fn matching_overloads(
    hydra_obj: &HydraObject,
    signature: &FunctionSignature,
    implicit_param: Option<&str>,
) -> Vec<usize> {
    signature
        .overloads
        .iter()
        .enumerate()
        .filter(|(_, overload)| accepts_arguments(hydra_obj, overload, implicit_param))
        .map(|(i, _)| i)
        .collect()
}

/// Narrow the overloads of `definition`'s call signature to those matching
/// `hydra_obj`.
pub fn narrow_overloads(definition: &mut DefinitionInfo, hydra_obj: &HydraObject) {
    let implicit_param = definition.implicit_param().map(str::to_owned);
    let Some(signature) = definition.call_signature_mut() else {
        return;
    };
    let matching = matching_overloads(hydra_obj, signature, implicit_param.as_deref());
    if matching.is_empty() {
        return;
    }
    let mut index = 0;
    signature.overloads.retain(|_| {
        let keep = matching.contains(&index);
        index += 1;
        keep
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ide::diagnostics::test_support::{build_hydra_object, codes, make_param};
    use crate::python::test_support::{sig_for, sig_param};
    use crate::yaml::{ConfigValue, HydraParameter, YamlValue};

    // ==================== validate_parameters tests ====================

    #[test]
    fn test_validate_missing_required_param() {
        let hydra_obj = build_hydra_object("my.Class", Vec::new(), 0, 0, 0, false);

        let signature = sig_for(
            "Class",
            vec![
                sig_param("self", ParameterKind::PositionalOrKeyword),
                ParameterInfo {
                    type_annotation: Some("int".to_string()),
                    ..sig_param("required_param", ParameterKind::PositionalOrKeyword)
                },
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("self"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert_eq!(diagnostics.len(), 1);
        assert!(
            diagnostics[0]
                .message
                .contains("Missing required parameter")
        );
        assert_eq!(
            diagnostics[0].code,
            Some(tower_lsp::lsp_types::NumberOrString::String(
                "missing-argument".to_string()
            ))
        );
    }

    #[test]
    fn test_validate_unknown_param_without_kwargs() {
        let params = vec![make_param("unknown_param", YamlValue::Null, 1)];
        let hydra_obj = build_hydra_object("my.Class", params, 0, 0, 0, false);

        let signature = sig_for(
            "Class",
            vec![sig_param("self", ParameterKind::PositionalOrKeyword)],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("self"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("Unknown parameter"));
        assert_eq!(
            diagnostics[0].code,
            Some(tower_lsp::lsp_types::NumberOrString::String(
                "unknown-argument".to_string()
            ))
        );
    }

    #[test]
    fn test_validate_unknown_param_with_kwargs() {
        let params = vec![make_param("any_param", YamlValue::Null, 1)];
        let hydra_obj = build_hydra_object("my.Class", params, 0, 0, 0, false);

        let signature = sig_for(
            "Class",
            vec![
                sig_param("self", ParameterKind::PositionalOrKeyword),
                sig_param("**kwargs", ParameterKind::VarKeyword),
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("self"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        // Should be a HINT, not ERROR
        assert!(
            diagnostics
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::HINT))
        );
        assert!(diagnostics.iter().any(|d| d.message.contains("**kwargs")));
    }

    #[test]
    fn test_classmethod_cls_not_required() {
        // cls should not be reported as a missing required parameter for classmethods
        let hydra_obj = build_hydra_object("my.Class.from_config", Vec::new(), 0, 0, 0, false);

        let signature = sig_for(
            "from_config",
            vec![
                sig_param("cls", ParameterKind::PositionalOrKeyword),
                ParameterInfo {
                    type_annotation: Some("str".to_string()),
                    ..sig_param("config_path", ParameterKind::PositionalOrKeyword)
                },
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("cls"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        // Should only report missing 'config_path', not 'cls'
        assert_eq!(
            diagnostics.len(),
            1,
            "Expected 1 diagnostic, got: {:?}",
            diagnostics
        );
        assert!(
            diagnostics[0].message.contains("config_path"),
            "Should report missing 'config_path', not 'cls': {}",
            diagnostics[0].message
        );
        assert!(
            !diagnostics[0].message.contains("cls"),
            "Should not mention 'cls' as missing: {}",
            diagnostics[0].message
        );
    }

    #[test]
    fn test_classmethod_cls_not_unknown_param() {
        // cls should not appear in expected params, so providing it should be flagged as unknown
        // But more importantly, not providing it should not be an error
        let params = vec![make_param(
            "config_path",
            YamlValue::String("path/to/config".to_string()),
            2,
        )];
        let hydra_obj = build_hydra_object("my.Class.from_config", params, 0, 0, 0, false);

        let signature = sig_for(
            "from_config",
            vec![
                sig_param("cls", ParameterKind::PositionalOrKeyword),
                ParameterInfo {
                    type_annotation: Some("str".to_string()),
                    ..sig_param("config_path", ParameterKind::PositionalOrKeyword)
                },
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("cls"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert!(
            diagnostics.is_empty(),
            "Should have no diagnostics when all required params are provided, but got: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_non_conventional_self_name_filtered() {
        // Instance method using "this" instead of "self" should still be filtered
        let hydra_obj = build_hydra_object("my.Class", Vec::new(), 0, 0, 0, false);

        let signature = sig_for(
            "__init__",
            vec![
                sig_param("this", ParameterKind::PositionalOrKeyword),
                ParameterInfo {
                    type_annotation: Some("int".to_string()),
                    ..sig_param("value", ParameterKind::PositionalOrKeyword)
                },
            ],
        );

        // "this" is the implicit first param, so it should be filtered
        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("this"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert_eq!(
            diagnostics.len(),
            1,
            "Expected 1 diagnostic for missing 'value', got: {:?}",
            diagnostics
        );
        assert!(
            diagnostics[0].message.contains("value"),
            "Should report missing 'value', not 'this': {}",
            diagnostics[0].message
        );
        assert!(
            !diagnostics[0].message.contains("this"),
            "Should not mention 'this' as missing: {}",
            diagnostics[0].message
        );
    }

    #[test]
    fn test_non_conventional_cls_name_filtered() {
        // Classmethod using "klass" instead of "cls" should still be filtered
        let params = vec![make_param(
            "config_path",
            YamlValue::String("path".to_string()),
            2,
        )];
        let hydra_obj = build_hydra_object("my.Class.from_config", params, 0, 0, 0, false);

        let signature = sig_for(
            "from_config",
            vec![
                sig_param("klass", ParameterKind::PositionalOrKeyword),
                ParameterInfo {
                    type_annotation: Some("str".to_string()),
                    ..sig_param("config_path", ParameterKind::PositionalOrKeyword)
                },
            ],
        );

        // "klass" is the implicit first param, so it should be filtered
        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("klass"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert!(
            diagnostics.is_empty(),
            "Should have no diagnostics when all required params are provided, but got: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_staticmethod_no_implicit_param() {
        // Static methods have no implicit parameter to filter
        let hydra_obj = build_hydra_object("my.Class.create", Vec::new(), 0, 0, 0, false);

        let signature = sig_for(
            "create",
            vec![ParameterInfo {
                type_annotation: Some("int".to_string()),
                ..sig_param("value", ParameterKind::PositionalOrKeyword)
            }],
        );

        // No implicit param for static methods
        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            None,
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert_eq!(
            diagnostics.len(),
            1,
            "Expected 1 diagnostic for missing 'value', got: {:?}",
            diagnostics
        );
        assert!(diagnostics[0].message.contains("value"));
    }

    // ==================== _partial_ support tests ====================

    #[test]
    fn test_partial_true_skips_missing_required_params() {
        let hydra_obj = build_hydra_object("my.Class", Vec::new(), 0, 0, 0, true);

        let signature = sig_for(
            "Class",
            vec![
                sig_param("self", ParameterKind::PositionalOrKeyword),
                ParameterInfo {
                    type_annotation: Some("int".to_string()),
                    ..sig_param("required_param", ParameterKind::PositionalOrKeyword)
                },
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("self"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert!(
            diagnostics.is_empty(),
            "Should have no diagnostics when _partial_: true, but got: {:?}",
            diagnostics
        );
    }

    #[test]
    fn test_partial_false_reports_missing_required_params() {
        let hydra_obj = build_hydra_object("my.Class", Vec::new(), 0, 0, 0, false);

        let signature = sig_for(
            "Class",
            vec![
                sig_param("self", ParameterKind::PositionalOrKeyword),
                ParameterInfo {
                    type_annotation: Some("int".to_string()),
                    ..sig_param("required_param", ParameterKind::PositionalOrKeyword)
                },
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("self"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert_eq!(diagnostics.len(), 1);
        assert!(
            diagnostics[0]
                .message
                .contains("Missing required parameter")
        );
    }

    #[test]
    fn test_partial_with_other_params() {
        let params = vec![
            make_param("valid_param", YamlValue::String("value".to_string()), 2),
            make_param("unknown_param", YamlValue::String("value".to_string()), 3),
        ];
        let hydra_obj = build_hydra_object("my.Class", params, 0, 0, 0, true);

        let signature = sig_for(
            "Class",
            vec![
                sig_param("self", ParameterKind::PositionalOrKeyword),
                ParameterInfo {
                    type_annotation: Some("int".to_string()),
                    ..sig_param("required_param", ParameterKind::PositionalOrKeyword)
                },
                ParameterInfo {
                    name: "valid_param".to_string(),
                    kind: ParameterKind::PositionalOrKeyword,
                    type_annotation: Some("str".to_string()),
                    default_value: Some("\"default\"".to_string()),
                },
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            &signature.name,
            Some("self"),
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("unknown_param"));
        assert!(diagnostics[0].message.contains("Unknown parameter"));
    }

    // ==================== positional-only tests ====================

    #[test]
    fn test_positional_only_passed_by_name_is_reported() {
        let hydra_obj = build_hydra_object(
            "mod.f",
            vec![make_param("a", YamlValue::Integer(1), 1)],
            0,
            0,
            0,
            false,
        );
        let signature = sig_for("f", vec![sig_param("a", ParameterKind::PositionalOnly)]);

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            "f",
            None,
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );

        // The one report names the real problem and points at `_args_`; the
        // parameter is not also reported as missing.
        assert_eq!(
            codes(&diagnostics),
            vec![
                DiagnosticRule::PositionalOnlyParameter
                    .as_code()
                    .to_string()
            ],
        );
    }

    /// `def f(a, /, **kw)` accepts the *key* `a=1` — it lands in `kw` — so
    /// there is no positional-only report. The positional slot is still empty
    /// though, which `f(a=1)` raises a `TypeError` for, so it is reported as a
    /// missing argument that `_args_` has to supply.
    #[test]
    fn test_required_positional_only_with_kwargs_is_still_missing() {
        let hydra_obj = build_hydra_object(
            "mod.f",
            vec![make_param("a", YamlValue::Integer(1), 1)],
            0,
            0,
            0,
            false,
        );
        let signature = sig_for(
            "f",
            vec![
                sig_param("a", ParameterKind::PositionalOnly),
                sig_param("kw", ParameterKind::VarKeyword),
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            "f",
            None,
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );

        assert_eq!(
            codes(&diagnostics),
            vec![DiagnosticRule::MissingArgument.as_code().to_string()],
        );
        assert!(diagnostics[0].message.contains(ARGS_KEY));
    }

    /// The same shape with a default: nothing is missing and the key is legal,
    /// so there is nothing at all to report.
    #[test]
    fn test_defaulted_positional_only_with_kwargs_is_clean() {
        let hydra_obj = build_hydra_object(
            "mod.f",
            vec![make_param("a", YamlValue::Integer(1), 1)],
            0,
            0,
            0,
            false,
        );
        let mut a = sig_param("a", ParameterKind::PositionalOnly);
        a.default_value = Some("0".to_string());
        let signature = sig_for("f", vec![a, sig_param("kw", ParameterKind::VarKeyword)]);

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            "f",
            None,
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert!(diagnostics.is_empty(), "got: {:?}", codes(&diagnostics));
    }

    /// Columns are UTF-16 code units, so the end of a key is its UTF-16 length,
    /// not its byte length.
    #[test]
    fn test_parameter_diagnostic_range_is_utf16() {
        let hydra_obj = build_hydra_object(
            "mod.f",
            vec![make_param("café", YamlValue::Integer(1), 1)],
            1,
            2,
            13,
            false,
        );
        let signature = sig_for(
            "f",
            vec![sig_param("a", ParameterKind::PositionalOrKeyword)],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            "f",
            None,
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        let unknown = &diagnostics[0];
        assert_eq!(
            unknown.range.end.character - unknown.range.start.character,
            4,
            "`café` is four UTF-16 units, five bytes"
        );
    }

    /// A diagnostic anchored to a parameter's line points at that parameter's
    /// column, not the `_target_` key's — the two only coincide in block style.
    #[test]
    fn test_parameter_diagnostics_point_at_the_parameter() {
        let mut param = make_param("nope", YamlValue::Integer(1), 1);
        if let ArgKind::Keyword { key_start, .. } = &mut param.kind {
            *key_start = 34;
        }
        let hydra_obj = build_hydra_object("mod.f", vec![param], 1, 9, 20, false);
        let signature = sig_for(
            "f",
            vec![sig_param("a", ParameterKind::PositionalOrKeyword)],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            "f",
            None,
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );

        let unknown = diagnostics
            .iter()
            .find(|d| {
                matches!(&d.code, Some(tower_lsp::lsp_types::NumberOrString::String(c))
                    if c == DiagnosticRule::UnknownArgument.as_code())
            })
            .expect("expected an unknown-argument diagnostic");
        assert_eq!(unknown.range.start.character, 34);
        assert_eq!(unknown.range.end.character, 34 + "nope".len() as u32);
    }

    /// `def f(a, /, **kw)` with `_args_: [1]` and `a: 2` binds `a` positionally
    /// and puts `{'a': 2}` in `kw` — two different bindings, not a conflict.
    #[test]
    fn test_positional_only_with_kwargs_is_not_already_assigned() {
        let mut hydra_obj = build_hydra_object(
            "mod.f",
            vec![
                make_param("a", YamlValue::Integer(2), 1),
                Parameter {
                    kind: ArgKind::Positional,
                    value: YamlValue::Integer(1),
                    config: ConfigValue::Other,
                    line: 2,
                    value_range: Default::default(),
                    suppressed_rules: HashSet::new(),
                    missing_values: Vec::new(),
                },
            ],
            0,
            0,
            0,
            false,
        );
        hydra_obj.args = Some(HydraParameter {
            value: None,
            line: 2,
            invalid: false,
            key_start: 0,
            value_start: 0,
            value_end: 0,
        });
        let signature = sig_for(
            "f",
            vec![
                sig_param("a", ParameterKind::PositionalOnly),
                sig_param("kw", ParameterKind::VarKeyword),
            ],
        );

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            "f",
            None,
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert!(
            !diagnostics.iter().any(|d| matches!(
                &d.code,
                Some(tower_lsp::lsp_types::NumberOrString::String(c))
                    if c == DiagnosticRule::ParameterAlreadyAssigned.as_code()
            )),
            "got: {:?}",
            diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
    }

    /// An overloaded symbol is only represented by its first declaration, so
    /// nothing about the arguments can be checked against it.
    #[test]
    fn test_overloaded_signature_skips_argument_validation() {
        let hydra_obj = build_hydra_object(
            "mod.f",
            vec![make_param("not_a_param", YamlValue::Integer(1), 1)],
            0,
            0,
            0,
            false,
        );
        let mut signature = sig_for(
            "f",
            vec![sig_param("a", ParameterKind::PositionalOrKeyword)],
        );
        signature.is_overloaded = true;

        let diagnostics = validate_parameters(
            &hydra_obj,
            &signature,
            "f",
            None,
            &HashSet::new(),
            DiagnosticRule::MissingArgument,
        );
        assert!(diagnostics.is_empty(), "got: {diagnostics:?}");
    }
}
