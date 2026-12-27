use std::collections::HashSet;

use tower_lsp::lsp_types::Diagnostic;

use super::diagnostic::diagnostic_in;
use crate::rules::DiagnosticRule;
use crate::yaml::{ARGS_KEY, ArgKind, HydraObject, MISSING, TARGET_KEY};

/// Report the OmegaConf MISSING values (`???`) in `hydra_obj`.
pub(super) fn missing_value_diagnostics(
    hydra_obj: &HydraObject,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let rule = DiagnosticRule::MissingValue;
    if hydra_obj.rule_suppressed(rule, suppressions) {
        return Vec::new();
    }
    let mut diagnostics = Vec::new();
    if hydra_obj.has_missing_target() {
        diagnostics.push(diagnostic_in(
            hydra_obj.target_range(),
            rule.default_severity(),
            Some(rule),
            format!(
                "'{TARGET_KEY}' is MISSING ('{MISSING}'); an override must supply it. \
                 hydrust does not check the arguments of this node"
            ),
        ));
    }
    let mut position = 0;
    for param in &hydra_obj.parameters {
        let argument = match &param.kind {
            ArgKind::Keyword { key, .. } => key.clone(),
            ArgKind::Positional => {
                let argument = format!("{ARGS_KEY}[{position}]");
                position += 1;
                argument
            }
        };
        if param.suppressed_rules.contains(&rule) {
            continue;
        }
        for missing in &param.missing_values {
            let skipped_by_partial =
                hydra_obj.may_be_partial() && !param.is_positional() && missing.path.is_empty();
            if missing.suppressed || skipped_by_partial {
                continue;
            }
            let (through, supplied) = match &missing.named_by {
                Some((interpolation, key)) => {
                    (format!(" through '{interpolation}'"), format!("'{key}'"))
                }
                None => (String::new(), "it".to_string()),
            };
            diagnostics.push(diagnostic_in(
                missing.range,
                rule.default_severity(),
                Some(rule),
                format!(
                    "'{argument}{}' is MISSING ('{MISSING}'){through}; an override must supply \
                     {supplied} before 'instantiate'",
                    missing.path
                ),
            ));
        }
    }
    diagnostics
}
#[cfg(test)]
mod tests {
    use tower_lsp::lsp_types::DiagnosticSeverity;

    use super::*;
    use crate::yaml::parse;

    type Start = (u32, u32);
    type End = (u32, u32);

    /// `((line, start), (end line, end), message)` of each `missing-value` diagnostic in
    /// `yaml`, over all its nodes, in source order.
    fn missing(yaml: &str, disabled: &[DiagnosticRule]) -> Vec<(Start, End, String)> {
        let parsed = parse(yaml).unwrap();
        let suppressions: HashSet<_> = parsed
            .file_suppressions
            .iter()
            .chain(disabled)
            .copied()
            .collect();
        let mut diagnostics: Vec<_> = parsed
            .hydra_objects
            .iter()
            .flat_map(|object| missing_value_diagnostics(object, &suppressions))
            .map(|d| {
                assert_eq!(
                    d.code,
                    Some(tower_lsp::lsp_types::NumberOrString::String(
                        "missing-value".to_string()
                    ))
                );
                assert_eq!(d.severity, Some(DiagnosticSeverity::WARNING));
                (
                    (d.range.start.line, d.range.start.character),
                    (d.range.end.line, d.range.end.character),
                    d.message,
                )
            })
            .collect();
        diagnostics.sort();
        diagnostics
    }

    fn message(argument: &str) -> String {
        format!("'{argument}' is MISSING ('???'); an override must supply it before 'instantiate'")
    }

    /// The `(line, start)` of each diagnostic.
    fn starts(yaml: &str) -> Vec<Start> {
        missing(yaml, &[])
            .into_iter()
            .map(|(start, ..)| start)
            .collect()
    }

    #[test]
    fn test_missing_arguments() {
        let yaml = "\
m:
  _target_: pkg.f
  a: ???
  b: '???'
  c: \"???\"
  d: [1, ???]
  e:
    k: ???
    l:
      - x: ???
  f: ok
  _args_: [???, [1, ???]]
";
        assert_eq!(
            missing(yaml, &[]),
            [
                ((2, 5), (2, 8), message("a")),
                ((3, 5), (3, 10), message("b")),
                ((4, 5), (4, 10), message("c")),
                ((5, 9), (5, 12), message("d[1]")),
                ((7, 7), (7, 10), message("e.k")),
                ((9, 11), (9, 14), message("e.l[0].x")),
                ((11, 11), (11, 14), message("_args_[0]")),
                ((11, 20), (11, 23), message("_args_[1][1]")),
            ]
        );
    }

    /// Text that only contains `???`, or is a block scalar with a line break after it, is not
    /// MISSING.
    #[test]
    fn test_other_text_is_not_missing() {
        let yaml = "\
m:
  _target_: pkg.f
  a: ????
  b: '??? '
  c: |
    ???
";
        assert!(missing(yaml, &[]).is_empty());
    }

    /// A nested `_target_` mapping reports its own MISSING values, once.
    #[test]
    fn test_nested_target_reports_its_own() {
        let yaml = "\
m:
  _target_: pkg.f
  a:
    _target_: pkg.g
    x: ???
  b: [{_target_: pkg.h, y: ???}]
";
        assert_eq!(
            missing(yaml, &[]),
            [
                ((4, 7), (4, 10), message("x")),
                ((5, 27), (5, 30), message("y"))
            ]
        );
    }

    #[test]
    fn test_missing_target() {
        let expected = "'_target_' is MISSING ('???'); an override must supply it. hydrust \
                        does not check the arguments of this node";
        let yaml = "m:\n  _target_: ???\n  a: 1\n";
        assert_eq!(
            missing(yaml, &[]),
            [((1, 12), (1, 15), expected.to_string())]
        );
        // Inside the quotes, as any `_target_` is underlined.
        let quoted = "m:\n  _target_: '???'\n";
        assert_eq!(
            missing(quoted, &[]),
            [((1, 13), (1, 16), expected.to_string())]
        );
    }

    /// Hydra leaves a MISSING keyword argument of a partial node unbound, but still reads the
    /// lists and mappings in its arguments, and its `_args_`.
    #[test]
    fn test_partial_skips_direct_keyword_arguments() {
        let yaml = "\
m:
  _target_: pkg.f
  _partial_: true
  a: ???
  b: [1, ???]
  c: {k: ???}
  _args_: [???]
";
        assert_eq!(
            missing(yaml, &[]),
            [
                ((4, 9), (4, 12), message("b[1]")),
                ((5, 9), (5, 12), message("c.k")),
                ((6, 11), (6, 14), message("_args_[0]")),
            ]
        );
        // `_partial_: false` skips nothing.
        let not_partial = yaml.replace("true", "false");
        assert_eq!(starts(&not_partial).len(), 4);
        // Nor does a partial parent: Hydra reads a child's arguments.
        let child = "\
m:
  _target_: pkg.f
  _partial_: true
  a:
    _target_: pkg.g
    x: ???
";
        assert_eq!(starts(child), [(5, 7)]);
    }

    /// A `_recursive_: false` parent passes its child as a config, but the target reads the
    /// MISSING value there, so it is still reported.
    #[test]
    fn test_non_recursive_parent_still_reports() {
        let yaml = "\
m:
  _target_: pkg.f
  _recursive_: false
  a:
    _target_: pkg.g
    x: ???
  b: [???]
";
        assert_eq!(starts(yaml), [(5, 7), (6, 6)]);
    }

    #[test]
    fn test_missing_values_are_suppressible() {
        let yaml = "\
m:
  _target_: pkg.f
  a: ???
  b:
    - 1
    - ???
";
        assert_eq!(starts(yaml), [(2, 5), (5, 6)]);

        let header = format!("# hydrust: ignore[missing-value]\n{yaml}");
        assert!(missing(&header, &[]).is_empty());
        assert!(missing(yaml, &[DiagnosticRule::MissingValue]).is_empty());

        let on_target = yaml.replace("pkg.f", "pkg.f  # hydrust: ignore[missing-value]");
        assert!(missing(&on_target, &[]).is_empty());

        // On the argument's line, the comment covers its nested values too.
        let on_argument = yaml
            .replace("a: ???", "a: ???  # hydrust: ignore[missing-value]")
            .replace("b:", "b:  # hydrust: ignore[missing-value]");
        assert!(missing(&on_argument, &[]).is_empty());

        // On a nested value's own line.
        let on_item = yaml.replace("- ???", "- ???  # hydrust: ignore[missing-value]");
        assert_eq!(starts(&on_item), [(2, 5)]);

        // Another rule's comment does not suppress it.
        let other = yaml.replace("- ???", "- ???  # hydrust: ignore[unknown-argument]");
        assert_eq!(starts(&other), [(2, 5), (5, 6)]);

        let missing_target = "m:\n  _target_: ???  # hydrust: ignore[missing-value]\n";
        assert!(missing(missing_target, &[]).is_empty());
    }
}
