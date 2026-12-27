use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

use super::diagnostic::diagnostic_in;
use crate::python::call_check::{ConfigContainer, TargetCallCheck};
use crate::rules::DiagnosticRule;
use crate::yaml::{ARGS_KEY, ArgKind, CONVERT_KEY, ConvertMode, HydraObject};

/// Report the argument types `check` found wrong in `hydra_obj`'s call.
///
/// ty's finding that no overload accepts the argument types is only reported when
/// `keys_match_an_overload`: otherwise the rules on keys already explain why no overload
/// matches. `hydra_objects` is every node in the file, by index.
pub(super) fn argument_type_diagnostics(
    hydra_obj: &HydraObject,
    hydra_objects: &[HydraObject],
    check: &TargetCallCheck,
    keys_match_an_overload: bool,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let rule = DiagnosticRule::InvalidArgumentType;
    if hydra_obj.rule_suppressed(rule, suppressions) {
        return Vec::new();
    }
    let mut diagnostics = Vec::new();
    for mismatch in &check.mismatches {
        let Some(param) = hydra_obj.parameters.get(mismatch.argument) else {
            continue;
        };
        let child = param.child().and_then(|child| hydra_objects.get(child));
        if param.suppressed_rules.contains(&rule)
            || child.is_some_and(|child| child.suppressed_rules.contains(&rule))
        {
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
            let because_none = |value, config, plain| {
                format!(
                    ". Hydra passes this {value} as a '{config}' because '{CONVERT_KEY}' is 'none'. \
                     Set '{CONVERT_KEY}: all' (or 'partial') on this node or a parent, or \
                     '# hydrust: convert[all]' for the file, to pass a plain '{plain}'"
                )
            };
            message.push_str(&match container {
                ConfigContainer::ListConfig => because_none("list", "ListConfig", "list"),
                ConfigContainer::DictConfig => because_none("mapping", "DictConfig", "dict"),
                ConfigContainer::Structured(mode) => {
                    let (mode, value) = match mode {
                        ConvertMode::Object => ("object", "an instance of its dataclass"),
                        _ => ("all", "a plain 'dict'"),
                    };
                    format!(
                        ". Hydra passes this structured config as a 'DictConfig'. \
                         Set '{CONVERT_KEY}: {mode}' on this node or a parent, or \
                         '# hydrust: convert[{mode}]' for the file, to pass {value}"
                    )
                }
            });
        }
        // A nested `_target_` mapping is underlined on its `_target_` line, which names what
        // it builds, rather than over every line of it.
        let range = child.map_or(param.value_range, |child| {
            let target = &child.target;
            Range::new(
                Position::new(target.line, target.key_start),
                Position::new(target.line, child.target_value_end()),
            )
        });
        diagnostics.push(diagnostic_in(
            range,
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
    use crate::yaml::parse;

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

    type Start = (u32, u32);
    type End = (u32, u32);

    /// `((line, start), (end line, end), message)` of each argument type diagnostic for the
    /// first node of `yaml`.
    fn argument_types(
        yaml: &str,
        check: &TargetCallCheck,
        keys_match_an_overload: bool,
        disabled: &[DiagnosticRule],
    ) -> Vec<(Start, End, String)> {
        let parsed = parse(yaml).unwrap();
        let suppressions: HashSet<_> = parsed
            .file_suppressions
            .iter()
            .chain(disabled)
            .copied()
            .collect();
        argument_type_diagnostics(
            &parsed.hydra_objects[0],
            &parsed.hydra_objects,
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
                (d.range.start.line, d.range.start.character),
                (d.range.end.line, d.range.end.character),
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
                (
                    (2, 6),
                    (2, 9),
                    expected("'xs' of 'f'") + &hint("list", "ListConfig", "list")
                ),
                ((3, 5), (3, 8), expected("'n' of 'f'")),
                ((4, 14), (4, 15), expected("'b' (_args_[1]) of 'f'")),
                (
                    (4, 11),
                    (4, 12),
                    expected("_args_[0] of 'f'") + &hint("mapping", "DictConfig", "dict")
                ),
                (
                    (1, 12),
                    (1, 17),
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
            .map(|((line, _), ..)| line)
            .collect();
        assert_eq!(lines, [3, 1]);

        let on_target = yaml.replace("pkg.f", "pkg.f  # hydrust: ignore[invalid-argument-type]");
        assert!(argument_types(&on_target, &check, true, &[]).is_empty());
        let file = format!("# hydrust: ignore[invalid-argument-type]\n{yaml}");
        assert!(argument_types(&file, &check, true, &[]).is_empty());
        assert!(
            argument_types(yaml, &check, true, &[DiagnosticRule::InvalidArgumentType]).is_empty()
        );

        // On a nested target's line, the comment also covers the parent's argument.
        let nested = "\
m:
  _target_: pkg.f
  a: {_target_: pkg.A}  # hydrust: ignore[invalid-argument-type]
  _args_:
    - _target_: pkg.B  # hydrust: ignore[invalid-argument-type]
      x: 1
";
        assert!(argument_types(nested, &check, false, &[]).is_empty());

        // The comment on a block nested target's `_target_` line, where it is underlined.
        let block = "\
m:
  _target_: pkg.f
  a:
    _target_: pkg.A  # hydrust: ignore[invalid-argument-type]
  _args_:
    - x: 1
      _target_: pkg.B  # hydrust: ignore[invalid-argument-type]
";
        assert!(argument_types(block, &check, false, &[]).is_empty());

        // Every argument on the comment's line.
        let shared = "\
m:
  _target_: pkg.f
  _args_: [1, a]  # hydrust: ignore[invalid-argument-type]
";
        assert!(argument_types(shared, &check, false, &[]).is_empty());
    }

    /// A list or mapping value is underlined whole, bracket to bracket, or from its first
    /// entry to the end of its last.
    #[test]
    fn test_argument_type_diagnostics_on_collections() {
        let yaml = "\
m:
  _target_: pkg.f
  flow: [1, 2]
  multiline: {a: 1,
    b: 2}
  block:
    - 1
    - [2,
       3]
  mapping:
    a: 1
    b:
      c: 2
  _args_:
    - [1, 2]
    - - 1
      - 2
    - a: 1
      b: 2
";
        let check = TargetCallCheck {
            callable: "f".to_string(),
            mismatches: (0..7).map(|i| mismatch(i, None, None)).collect(),
            no_matching_overload: false,
        };
        let ranges: Vec<_> = argument_types(yaml, &check, true, &[])
            .into_iter()
            .map(|(start, end, _)| (start, end))
            .collect();
        assert_eq!(
            ranges,
            [
                ((2, 8), (2, 14)),
                ((3, 13), (4, 9)),
                ((6, 4), (8, 9)),
                ((10, 4), (12, 10)),
                ((14, 6), (14, 12)),
                ((15, 6), (16, 9)),
                ((17, 6), (18, 10)),
            ]
        );
    }
}
