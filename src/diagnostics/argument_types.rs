use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};

use super::{create_diagnostic, diagnostic_in};
use crate::python::call_check::{ConfigContainer, TargetCallCheck};
use crate::rules::DiagnosticRule;
use crate::yaml::{ARGS_KEY, ArgKind, CONVERT_KEY, HydraObject, utf16_len};

/// Report the argument types `check` found wrong in `hydra_obj`'s call.
///
/// ty's finding that no overload accepts the argument types is only reported when
/// `keys_match_an_overload`: otherwise the rules on keys already explain why no overload
/// matches.
pub(super) fn argument_type_diagnostics(
    hydra_obj: &HydraObject,
    check: &TargetCallCheck,
    keys_match_an_overload: bool,
    file_suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let rule = DiagnosticRule::InvalidArgumentType;
    if hydra_obj.rule_suppressed(rule, file_suppressions) {
        return Vec::new();
    }
    let mut diagnostics = Vec::new();
    for mismatch in &check.mismatches {
        let param = &hydra_obj.parameters[mismatch.argument];
        if param.suppressed_rules.contains(&rule) {
            continue;
        }
        let argument = match (&param.kind, &mismatch.parameter) {
            (ArgKind::Keyword { key, .. }, _) => format!("'{key}'"),
            (ArgKind::Positional, parameter) => {
                let position = hydra_obj.parameters[..mismatch.argument]
                    .iter()
                    .filter(|p| p.is_positional())
                    .count();
                match parameter {
                    Some(name) => format!("'{name}' ({ARGS_KEY}[{position}])"),
                    None => format!("{ARGS_KEY}[{position}]"),
                }
            }
        };
        let mut message = format!(
            "Invalid value for {argument} of '{}': expected '{}', found '{}'",
            check.callable, mismatch.expected, mismatch.found
        );
        if let Some(container) = mismatch.config_container {
            let (value, config, plain) = match container {
                ConfigContainer::ListConfig => ("list", "ListConfig", "list"),
                ConfigContainer::DictConfig => ("mapping", "DictConfig", "dict"),
            };
            message.push_str(&format!(
                ". Hydra passes this {value} as a '{config}' because '{CONVERT_KEY}' is 'none'. \
                 Set '{CONVERT_KEY}: all' (or 'partial') on this node or a parent, or \
                 '# hydrust: convert[all]' for the file, to pass a plain '{plain}'"
            ));
        }
        // A list or mapping value has no columns of its own, so a keyword's key stands in.
        let (start, end) = match &param.kind {
            ArgKind::Keyword { key, key_start } if param.value_end <= param.value_start => {
                (*key_start, key_start + utf16_len(key))
            }
            _ => (param.value_start, param.value_end),
        };
        diagnostics.push(create_diagnostic(
            param.line,
            start,
            end,
            DiagnosticSeverity::ERROR,
            Some(rule),
            message,
        ));
    }
    if check.no_matching_overload && keys_match_an_overload {
        diagnostics.push(diagnostic_in(
            hydra_obj.target_range(),
            DiagnosticSeverity::ERROR,
            Some(rule),
            format!(
                "No overload of '{}' accepts these argument types",
                check.callable
            ),
        ));
    }
    diagnostics
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::YamlParser;

    fn mismatch(
        argument: usize,
        parameter: Option<&str>,
        config_container: Option<ConfigContainer>,
    ) -> crate::python::call_check::ArgumentTypeMismatch {
        crate::python::call_check::ArgumentTypeMismatch {
            argument,
            parameter: parameter.map(str::to_string),
            expected: "list[int]".to_string(),
            found: "ListConfig".to_string(),
            config_container,
        }
    }

    /// `(line, start, end, message)` of each argument type diagnostic for the first node of
    /// `yaml`.
    fn argument_types(
        yaml: &str,
        check: &TargetCallCheck,
        keys_match_an_overload: bool,
        disabled: &[DiagnosticRule],
    ) -> Vec<(u32, u32, u32, String)> {
        let parsed = YamlParser::parse(yaml).unwrap();
        let suppressions: HashSet<_> = parsed
            .file_suppressions
            .iter()
            .chain(disabled)
            .copied()
            .collect();
        argument_type_diagnostics(
            &parsed.hydra_objects[0],
            check,
            keys_match_an_overload,
            &suppressions,
        )
        .into_iter()
        .map(|d| {
            assert_eq!(
                d.code,
                Some(tower_lsp::lsp_types::NumberOrString::String(
                    "invalid-argument-type".to_string()
                ))
            );
            assert_eq!(d.severity, Some(DiagnosticSeverity::ERROR));
            (
                d.range.start.line,
                d.range.start.character,
                d.range.end.character,
                d.message,
            )
        })
        .collect()
    }

    #[test]
    fn test_argument_type_diagnostics() {
        let yaml = "\
m:
  _target_: pkg.f
  xs: [1]
  n: \"3\"
  _args_: [a, b]
";
        let check = TargetCallCheck {
            callable: "f".to_string(),
            mismatches: vec![
                mismatch(0, Some("xs"), Some(ConfigContainer::ListConfig)),
                mismatch(1, Some("n"), None),
                mismatch(3, Some("b"), None),
                mismatch(2, None, Some(ConfigContainer::DictConfig)),
            ],
            no_matching_overload: true,
        };
        let expected = |text: &str| {
            format!("Invalid value for {text}: expected 'list[int]', found 'ListConfig'")
        };
        let hint = |value: &str, config: &str, plain: &str| {
            format!(
                ". Hydra passes this {value} as a '{config}' because '_convert_' is 'none'. \
                 Set '_convert_: all' (or 'partial') on this node or a parent, or \
                 '# hydrust: convert[all]' for the file, to pass a plain '{plain}'"
            )
        };
        assert_eq!(
            argument_types(yaml, &check, true, &[]),
            [
                // A list value has no columns, so the key stands in.
                (
                    2,
                    2,
                    4,
                    expected("'xs' of 'f'") + &hint("list", "ListConfig", "list")
                ),
                (3, 5, 8, expected("'n' of 'f'")),
                (4, 14, 15, expected("'b' (_args_[1]) of 'f'")),
                (
                    4,
                    11,
                    12,
                    expected("_args_[0] of 'f'") + &hint("mapping", "DictConfig", "dict")
                ),
                (
                    1,
                    12,
                    17,
                    "No overload of 'f' accepts these argument types".to_string()
                ),
            ]
        );

        // The overload finding needs the keys to match an overload.
        assert_eq!(argument_types(yaml, &check, false, &[]).len(), 4);
    }

    #[test]
    fn test_argument_type_diagnostics_are_suppressible() {
        let check = TargetCallCheck {
            callable: "f".to_string(),
            mismatches: vec![mismatch(0, Some("a"), None), mismatch(1, Some("b"), None)],
            no_matching_overload: true,
        };
        let yaml = "\
m:
  _target_: pkg.f
  a: 1  # hydrust: ignore[invalid-argument-type]
  b: 2
";
        let lines: Vec<_> = argument_types(yaml, &check, true, &[])
            .into_iter()
            .map(|(line, ..)| line)
            .collect();
        assert_eq!(lines, [3, 1]);

        let on_target = yaml.replace("pkg.f", "pkg.f  # hydrust: ignore[invalid-argument-type]");
        assert!(argument_types(&on_target, &check, true, &[]).is_empty());
        let file = format!("# hydrust: ignore[invalid-argument-type]\n{yaml}");
        assert!(argument_types(&file, &check, true, &[]).is_empty());
        assert!(
            argument_types(yaml, &check, true, &[DiagnosticRule::InvalidArgumentType]).is_empty()
        );
    }
}
