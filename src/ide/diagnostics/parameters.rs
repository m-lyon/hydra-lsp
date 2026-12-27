use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, Range};

use super::diagnostic::rule_diagnostic;
use crate::python::model::{FunctionSignature, ParameterInfo, ParameterKind};
use crate::rules::DiagnosticRule;
use crate::yaml::{ARGS_KEY, ArgKind, HydraObject, Parameter, line_range, utf16_len};

struct KeywordArg<'a> {
    param: &'a Parameter,
    key: &'a str,
    key_start: u32,
}

/// The part of a call that a [`Problem`] is about.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Subject<'a> {
    Keyword(&'a str),
    MissingParameter(&'a str),
    PositionalArguments,
}

/// A reason why a signature does not accept a call, or a hint on how it does.
struct Problem<'a> {
    rule: DiagnosticRule,
    subject: Subject<'a>,
    range: Range,
    message: String,
    /// If the overloads give different problems for one subject, the highest rank is reported.
    rank: usize,
    ignored: bool,
}

impl Problem<'_> {
    fn is_error(&self) -> bool {
        self.rule != DiagnosticRule::KwargsArgument
    }
}

/// How a node's keys and `_args_` bind to a signature's parameters. Argument
/// types are checked by ty instead, in [`crate::ide::call_check`].
struct ArgumentBinding<'a> {
    hydra_obj: &'a HydraObject,
    display_name: &'a str,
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
            // Overloads can give the implicit parameter different names, so it is not compared.
            params: signature
                .parameters
                .iter()
                .skip(usize::from(implicit_param.is_some()))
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

    /// A problem with `arg`, reported on its key.
    fn at_key(&self, arg: &KeywordArg<'a>, rule: DiagnosticRule, message: String) -> Problem<'a> {
        let key_end = arg.key_start + utf16_len(arg.key);
        Problem {
            rule,
            subject: Subject::Keyword(arg.key),
            range: line_range(arg.param.line, arg.key_start, key_end),
            message,
            rank: usize::from(rule != DiagnosticRule::UnknownArgument),
            ignored: arg.param.suppressed_rules.contains(&rule),
        }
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

/// Validate parameters against a function signature, or against each overload of one that has no
/// implementation, such as in a stub.
///
/// `implicit_param` is the name of the implicit first parameter (e.g. `self` / `cls`)
/// that should be excluded from validation. Pass `None` for plain functions and
/// static methods.
pub(crate) fn validate_parameters(
    hydra_obj: &HydraObject,
    signature: &FunctionSignature,
    display_name: &str,
    implicit_param: Option<&str>,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let problems_with = |signature| {
        let binding = ArgumentBinding::new(hydra_obj, signature, display_name, implicit_param);
        let mut found = problems(&binding);
        found.retain(|it| !it.ignored && !hydra_obj.rule_suppressed(it.rule, suppressions));
        found
    };
    let found = if signature.is_overloaded {
        let by_overload = signature.overloads.iter().map(problems_with).collect();
        overload_problems(hydra_obj, display_name, by_overload)
    } else {
        problems_with(signature)
    };
    found
        .into_iter()
        .map(|found| rule_diagnostic(found.range, found.rule, found.message))
        .collect()
}

/// Whether `signature` accepts the arguments that `hydra_obj` passes: its keys, its `_args_`
/// count and, unless it is `_partial_`, every required parameter. An `ignore` comment does not
/// change this.
pub(crate) fn accepts_arguments(
    hydra_obj: &HydraObject,
    signature: &FunctionSignature,
    implicit_param: Option<&str>,
) -> bool {
    let binding = ArgumentBinding::new(hydra_obj, signature, "", implicit_param);
    !problems(&binding).iter().any(Problem::is_error)
}

/// The problems of the call of `hydra_obj`, from the problems that each overload has with it.
/// There are none if one overload accepts the call.
fn overload_problems<'a>(
    hydra_obj: &HydraObject,
    display_name: &str,
    mut by_overload: Vec<Vec<Problem<'a>>>,
) -> Vec<Problem<'a>> {
    for problems in &mut by_overload {
        problems.retain(Problem::is_error);
    }
    if by_overload.iter().any(Vec::is_empty) {
        return Vec::new();
    }
    let shared = shared_problems(&by_overload);
    if by_overload.is_empty() || !shared.is_empty() {
        return shared;
    }
    vec![no_overload_accepts(hydra_obj, display_name, &by_overload)]
}

/// The problems with a subject that every overload has a problem with.
fn shared_problems<'a>(by_overload: &[Vec<Problem<'a>>]) -> Vec<Problem<'a>> {
    let Some((first, others)) = by_overload.split_first() else {
        return Vec::new();
    };
    first
        .iter()
        .filter_map(|found| {
            let mut reported = found;
            for problems in others {
                let same = problems
                    .iter()
                    .find(|other| other.subject == found.subject)?;
                if same.rank > reported.rank {
                    reported = same;
                }
            }
            Some(Problem {
                message: reported.message.clone(),
                // Two entries can have the same key.
                range: found.range,
                ..*reported
            })
        })
        .collect()
}

/// The problem of a call that no overload accepts, when each one has a different reason.
fn no_overload_accepts<'a>(
    hydra_obj: &HydraObject,
    display_name: &str,
    by_overload: &[Vec<Problem<'a>>],
) -> Problem<'a> {
    // The arguments that each overload still needs, if that is all it needs.
    let mut needed: Vec<Vec<&str>> = Vec::new();
    let mut rejected: Vec<&str> = Vec::new();
    let mut rejection = DiagnosticRule::UnknownArgument;
    let mut rank = 0;
    for problems in by_overload {
        let mut missing = Vec::new();
        let mut is_missing_only = true;
        for found in problems {
            let argument = match found.subject {
                Subject::MissingParameter(name) => {
                    missing.push(name);
                    continue;
                }
                Subject::Keyword(key) => key,
                Subject::PositionalArguments => ARGS_KEY,
            };
            is_missing_only = false;
            if !rejected.contains(&argument) {
                rejected.push(argument);
            }
            if found.rank > rank {
                (rejection, rank) = (found.rule, found.rank);
            }
        }
        if is_missing_only && !needed.contains(&missing) {
            needed.push(missing);
        }
    }

    let quoted = |names: &[&str]| {
        let names: Vec<_> = names.iter().map(|name| format!("'{name}'")).collect();
        names.join(" and ")
    };
    let (rule, message) = if needed.is_empty() {
        let position = |argument: &&str| {
            let mut keys = hydra_obj.parameters.iter().map(Parameter::key);
            keys.position(|key| key == Some(*argument))
        };
        rejected.sort_by_key(position);
        let message = format!(
            "No overload of '{display_name}' accepts {} together",
            quoted(&rejected)
        );
        (rejection, message)
    } else {
        // An overload that needs more than another one is not worth a mention.
        let all = needed.clone();
        needed.retain(|names| {
            !all.iter()
                .any(|other| other.len() < names.len() && other.iter().all(|it| names.contains(it)))
        });
        let message = match needed.as_slice() {
            [names] => format!(
                "Missing required {} {} for '{display_name}'",
                if names.len() == 1 {
                    "parameter"
                } else {
                    "parameters"
                },
                quoted(names)
            ),
            _ => {
                let choices: Vec<_> = needed.iter().map(|names| quoted(names)).collect();
                format!(
                    "Missing required parameters for '{display_name}': {}",
                    choices.join(", or ")
                )
            }
        };
        (DiagnosticRule::MissingArgument, message)
    };
    Problem {
        rule,
        subject: Subject::PositionalArguments,
        range: hydra_obj.target_range(),
        message,
        rank: 0,
        ignored: false,
    }
}

fn problems<'a>(binding: &ArgumentBinding<'a>) -> Vec<Problem<'a>> {
    let mut problems = Vec::new();
    check_positional_only_keywords(binding, &mut problems);
    check_unknown_keywords(binding, &mut problems);
    check_missing_arguments(binding, &mut problems);
    check_already_assigned(binding, &mut problems);
    check_too_many_positional(binding, &mut problems);
    problems
}

fn check_positional_only_keywords<'a>(
    binding: &ArgumentBinding<'a>,
    problems: &mut Vec<Problem<'a>>,
) {
    if binding.has_var_keyword {
        return;
    }
    let rule = DiagnosticRule::PositionalOnlyParameter;
    for arg in &binding.keywords {
        let positional_only = binding
            .named(arg.key)
            .is_some_and(|p| p.kind == ParameterKind::PositionalOnly);
        if positional_only {
            problems.push(binding.at_key(
                arg,
                rule,
                format!(
                    "Parameter '{}' of '{}' is positional-only; pass it via {}",
                    arg.key, binding.display_name, ARGS_KEY
                ),
            ));
        }
    }
}

fn check_unknown_keywords<'a>(binding: &ArgumentBinding<'a>, problems: &mut Vec<Problem<'a>>) {
    let rule = DiagnosticRule::UnknownArgument;
    let kwargs_rule = DiagnosticRule::KwargsArgument;
    let mut hinted = HashSet::new();
    for arg in &binding.keywords {
        if binding.named(arg.key).is_some() {
            continue;
        }
        if !binding.has_var_keyword {
            problems.push(binding.at_key(
                arg,
                rule,
                format!(
                    "Unknown parameter '{}' for '{}'",
                    arg.key, binding.display_name
                ),
            ));
        } else if hinted.insert(arg.key) {
            problems.push(binding.at_key(
                arg,
                kwargs_rule,
                format!("Parameter '{}' will be passed via **kwargs", arg.key),
            ));
        }
    }
}

fn check_missing_arguments<'a>(binding: &ArgumentBinding<'a>, problems: &mut Vec<Problem<'a>>) {
    let rule = DiagnosticRule::MissingArgument;
    if binding.hydra_obj.may_be_partial() {
        return;
    }
    for param in &binding.params {
        let positional_only = param.kind == ParameterKind::PositionalOnly;
        let accounted_for_by_keyword =
            binding.has_keyword(&param.name) && !(positional_only && binding.has_var_keyword);

        if param.is_required()
            && !accounted_for_by_keyword
            && !binding.is_positionally_covered(&param.name)
            && !(binding.hydra_obj.args_are_unknown() && param.binds_positionally())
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
            problems.push(Problem {
                rule,
                subject: Subject::MissingParameter(&param.name),
                range: binding.hydra_obj.target_range(),
                message,
                rank: 0,
                ignored: false,
            });
        }
    }
}

fn check_already_assigned<'a>(binding: &ArgumentBinding<'a>, problems: &mut Vec<Problem<'a>>) {
    let rule = DiagnosticRule::ParameterAlreadyAssigned;
    let mut seen = HashSet::new();
    for arg in &binding.keywords {
        if !seen.insert(arg.key) {
            continue;
        }
        let assigned_twice = binding
            .positionally_covered()
            .any(|p| p.name == arg.key && p.kind != ParameterKind::PositionalOnly);
        if assigned_twice {
            problems.push(binding.at_key(
                arg,
                rule,
                format!(
                    "'{}' got multiple values for argument '{}' (already provided positionally via _args_)",
                    binding.display_name, arg.key
                ),
            ));
        }
    }
}

fn check_too_many_positional<'a>(binding: &ArgumentBinding<'a>, problems: &mut Vec<Problem<'a>>) {
    let rule = DiagnosticRule::TooManyPositionalArguments;
    let capacity = binding.positional_params().count();
    if binding.num_positional_args > capacity
        && !binding.has_var_positional
        && let Some(ref hp) = binding.hydra_obj.args
    {
        problems.push(Problem {
            rule,
            subject: Subject::PositionalArguments,
            range: line_range(hp.line, hp.key_start, hp.key_start + ARGS_KEY.len() as u32),
            message: format!(
                "'{}' takes {} positional argument(s) but {} were given via _args_",
                binding.display_name, capacity, binding.num_positional_args
            ),
            rank: capacity,
            ignored: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use tower_lsp::lsp_types::DiagnosticSeverity;

    use super::*;
    use crate::ide::diagnostics::test_support::{
        build_hydra_object, codes, make_param, test_env, validate_document,
    };
    use crate::python::test_support::{sig_for, sig_param};
    use crate::yaml::document::Document;
    use crate::yaml::{ConfigValue, HydraParameter, KeywordValue, YamlValue};

    /// The diagnostics of `object` with no rule off. `implicit` is the parameter that Python fills.
    fn check(
        object: &HydraObject,
        signature: &FunctionSignature,
        implicit: Option<&str>,
    ) -> Vec<Diagnostic> {
        let no_rules = HashSet::new();
        validate_parameters(object, signature, &signature.name, implicit, &no_rules)
    }

    fn typed_param(name: &str, annotation: &str) -> ParameterInfo {
        ParameterInfo {
            type_annotation: Some(annotation.to_string()),
            ..sig_param(name, ParameterKind::PositionalOrKeyword)
        }
    }

    // ==================== validate_parameters tests ====================

    #[test]
    fn test_validate_missing_required_param() {
        let hydra_obj = build_hydra_object("my.Class", Vec::new(), 0, 0, 0, false);

        let signature = sig_for(
            "Class",
            vec![
                sig_param("self", ParameterKind::PositionalOrKeyword),
                typed_param("required_param", "int"),
            ],
        );

        let diagnostics = check(&hydra_obj, &signature, Some("self"));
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

        let diagnostics = check(&hydra_obj, &signature, Some("self"));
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

        let diagnostics = check(&hydra_obj, &signature, Some("self"));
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
                typed_param("config_path", "str"),
            ],
        );

        let diagnostics = check(&hydra_obj, &signature, Some("cls"));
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
                typed_param("config_path", "str"),
            ],
        );

        let diagnostics = check(&hydra_obj, &signature, Some("cls"));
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
                typed_param("value", "int"),
            ],
        );

        // "this" is the implicit first param, so it should be filtered
        let diagnostics = check(&hydra_obj, &signature, Some("this"));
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
                typed_param("config_path", "str"),
            ],
        );

        // "klass" is the implicit first param, so it should be filtered
        let diagnostics = check(&hydra_obj, &signature, Some("klass"));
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

        let signature = sig_for("create", vec![typed_param("value", "int")]);

        // No implicit param for static methods
        let diagnostics = check(&hydra_obj, &signature, None);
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
                typed_param("required_param", "int"),
            ],
        );

        let diagnostics = check(&hydra_obj, &signature, Some("self"));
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
                typed_param("required_param", "int"),
            ],
        );

        let diagnostics = check(&hydra_obj, &signature, Some("self"));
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
                typed_param("required_param", "int"),
                ParameterInfo {
                    name: "valid_param".to_string(),
                    kind: ParameterKind::PositionalOrKeyword,
                    type_annotation: Some("str".to_string()),
                    default_value: Some("\"default\"".to_string()),
                },
            ],
        );

        let diagnostics = check(&hydra_obj, &signature, Some("self"));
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

        let diagnostics = check(&hydra_obj, &signature, None);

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

        let diagnostics = check(&hydra_obj, &signature, None);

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

        let diagnostics = check(&hydra_obj, &signature, None);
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

        let diagnostics = check(&hydra_obj, &signature, None);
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

        let diagnostics = check(&hydra_obj, &signature, None);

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
            value: KeywordValue::Known(None),
            line: 2,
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

        let diagnostics = check(&hydra_obj, &signature, None);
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

    // ==================== overloads with no implementation ====================

    /// `code: message` of each diagnostic for `arguments`, the lines of a node, when it calls
    /// `f`, whose overloads in a stub have the parameters `overloads`.
    fn reports(overloads: &[&str], arguments: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let stub: String = overloads
            .iter()
            .map(|parameters| format!("@overload\ndef f({parameters}): ...\n"))
            .collect();
        let stub = format!("from typing import overload\n{stub}");
        std::fs::write(dir.path().join("stub.pyi"), stub).unwrap();
        let (db, config) = test_env(Some(dir.path()));
        let doc = Document::new(&db, format!("f:\n  _target_: stub.f\n{arguments}"), 0, None);
        let mut found: Vec<_> = validate_document(&db, doc, config)
            .into_iter()
            .map(|found| {
                let rule = DiagnosticRule::of(&found).expect("a rule");
                format!("{}: {}", rule.as_code(), found.message)
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_call_that_one_overload_accepts_is_clean() {
        let overloads = ["a: int", "a: int, b: int", "*, c: int"];
        for arguments in [
            "  a: 1\n",
            "  a: 1\n  b: 1\n",
            "  c: 1\n",
            "  _partial_: true\n",
        ] {
            assert!(reports(&overloads, arguments).is_empty(), "{arguments}");
        }
    }

    #[test]
    fn a_problem_that_every_overload_has_is_reported() {
        let overloads = ["a: int", "a: int, b: int"];
        assert_eq!(
            reports(&overloads, ""),
            ["missing-argument: Missing required parameter 'a' for 'f'"]
        );
        assert_eq!(
            reports(&overloads, "  a: 1\n  z: 1\n"),
            ["unknown-argument: Unknown parameter 'z' for 'f'"]
        );
        assert_eq!(
            reports(&overloads, "  _args_: [1, 2, 3]\n"),
            [
                "too-many-positional-arguments: 'f' takes 2 positional argument(s) but 3 were given via _args_"
            ]
        );
        assert_eq!(
            reports(&overloads, "  _args_: [1]\n  a: 1\n"),
            [
                "parameter-already-assigned: 'f' got multiple values for argument 'a' (already provided positionally via _args_)"
            ]
        );
    }

    #[test]
    fn the_most_specific_reason_against_a_key_is_reported() {
        assert_eq!(
            reports(&["", "x: int = 0, /"], "  x: 1\n"),
            [
                "positional-only-parameter: Parameter 'x' of 'f' is positional-only; pass it via _args_"
            ]
        );
    }

    #[test]
    fn overloads_that_need_different_arguments_are_named_together() {
        assert_eq!(
            reports(&["a: int", "b: int, c: int", "*, a: int, d: int"], ""),
            ["missing-argument: Missing required parameters for 'f': 'a', or 'b' and 'c'"]
        );
        assert_eq!(
            reports(&["a: int", "b: int, c: int"], "  b: 1\n"),
            ["missing-argument: Missing required parameter 'c' for 'f'"]
        );
    }

    #[test]
    fn arguments_that_no_overload_accepts_together_are_reported() {
        assert_eq!(
            reports(&["a: int", "b: int"], "  a: 1\n  b: 1\n"),
            ["unknown-argument: No overload of 'f' accepts 'a' and 'b' together"]
        );
        let ignored = "  a: 1\n  b: 1  # hydrust: ignore[unknown-argument]\n";
        assert!(reports(&["a: int", "b: int"], ignored).is_empty());
    }

    #[test]
    fn an_ignored_key_does_not_change_the_other_reports() {
        let ignored = "  a: 1\n  z: 1  # hydrust: ignore[unknown-argument]\n";
        assert!(reports(&["a: int", "a: int, b: int"], ignored).is_empty());
    }

    #[test]
    fn a_suppressed_problem_does_not_hide_a_missing_argument() {
        let ignored = "  z: 1  # hydrust: ignore[unknown-argument]\n";
        assert_eq!(
            reports(&["a: int", "b: int"], ignored),
            ["missing-argument: Missing required parameters for 'f': 'a', or 'b'"]
        );
    }

    #[test]
    fn a_key_that_an_overload_takes_as_kwargs_is_clean() {
        assert!(reports(&["a: int", "**kwargs: int"], "  z: 1\n").is_empty());
    }
}
