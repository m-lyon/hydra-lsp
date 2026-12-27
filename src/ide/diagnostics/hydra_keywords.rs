use std::collections::HashSet;

use tower_lsp::lsp_types::Diagnostic;

use super::diagnostic::rule_diagnostic;
use crate::rules::DiagnosticRule;
use crate::yaml::{
    ARGS_KEY, CONVERT_KEY, ConvertMode, HydraObject, HydraParameter, InstantiateDirectives,
    RECURSIVE_KEY, line_range,
};

/// Validate Hydra keyword values (_partial_, _recursive_, _convert_, _args_).
pub(super) fn validate_hydra_keywords(
    hydra_obj: &HydraObject,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    if hydra_obj.rule_suppressed(DiagnosticRule::InvalidHydraParameter, suppressions) {
        return Vec::new();
    }

    hydra_obj
        .keywords()
        .into_iter()
        .filter_map(|(keyword, hp)| Some((keyword, hp.filter(HydraParameter::is_invalid)?)))
        .map(|(keyword, hp)| {
            rule_diagnostic(
                line_range(hp.line, hp.key_start, hp.key_start + keyword.len() as u32),
                DiagnosticRule::InvalidHydraParameter,
                format!(
                    "Invalid value for '{}': must be {}",
                    keyword,
                    expected_hydra_keyword_value(keyword)
                ),
            )
        })
        .collect()
}

fn expected_hydra_keyword_value(keyword: &str) -> String {
    match keyword {
        CONVERT_KEY => format!("one of: {}", ConvertMode::variants().join(", ")),
        ARGS_KEY => "a list".to_string(),
        // _partial_ and _recursive_
        _ => "a boolean (true or false)".to_string(),
    }
}

/// Validate the values of the file's `# hydrust: convert[...]` and
/// `# hydrust: recursive[...]` directives.
pub(super) fn validate_instantiate_directives(
    directives: &InstantiateDirectives,
    suppressions: &HashSet<DiagnosticRule>,
) -> Vec<Diagnostic> {
    let rule = DiagnosticRule::InvalidHydraParameter;
    if suppressions.contains(&rule) {
        return Vec::new();
    }
    [
        (
            InstantiateDirectives::CONVERT,
            CONVERT_KEY,
            directives
                .convert
                .as_ref()
                .map(HydraParameter::without_value),
        ),
        (
            InstantiateDirectives::RECURSIVE,
            RECURSIVE_KEY,
            directives
                .recursive
                .as_ref()
                .map(HydraParameter::without_value),
        ),
    ]
    .into_iter()
    .filter_map(|(name, keyword, hp)| Some((name, keyword, hp.filter(HydraParameter::is_invalid)?)))
    .map(|(name, keyword, hp)| {
        rule_diagnostic(
            line_range(hp.line, hp.value_start, hp.value_end),
            rule,
            format!(
                "Invalid value for the '{name}' directive: must be {}",
                expected_hydra_keyword_value(keyword)
            ),
        )
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ide::diagnostics::test_support::build_hydra_object;
    use crate::yaml::{KeywordValue, parse};

    #[test]
    fn test_invalid_instantiate_directives_are_reported() {
        let content = "\
# hydrust: convert[everything]
# hydrust: recursive[yes]
a:
  _target_: pkg.A
";
        let parsed_content = parse(content).unwrap();
        let invalid: Vec<_> = validate_instantiate_directives(
            &parsed_content.instantiate_directives,
            &parsed_content.file_suppressions,
        )
        .into_iter()
        .filter(|d| {
            d.code
                == Some(tower_lsp::lsp_types::NumberOrString::String(
                    "invalid-hydra-parameter".to_string(),
                ))
        })
        .map(|d| (d.range.start.line, d.range.start.character, d.message))
        .collect();
        assert_eq!(
            invalid,
            [
                (
                    0,
                    19,
                    "Invalid value for the 'convert' directive: must be one of: none, partial, all, object"
                        .to_string()
                ),
                (
                    1,
                    21,
                    "Invalid value for the 'recursive' directive: must be a boolean (true or false)"
                        .to_string()
                ),
            ]
        );

        let suppressed = format!("# hydrust: ignore[invalid-hydra-parameter]\n{content}");
        let parsed_content = parse(&suppressed).unwrap();
        assert!(
            validate_instantiate_directives(
                &parsed_content.instantiate_directives,
                &parsed_content.file_suppressions,
            )
            .iter()
            .all(|d| !d.message.contains("directive"))
        );
    }

    #[test]
    fn test_invalid_recursive_value_diagnostic() {
        let mut hydra_object = build_hydra_object("InvalidTarget", Vec::new(), 0, 0, 0, false);
        hydra_object.recursive = Some(HydraParameter {
            value: KeywordValue::Invalid,
            line: 1,
            key_start: 0,
            value_start: 0,
            value_end: 0,
        });
        let diagnostics = validate_hydra_keywords(&hydra_object, &HashSet::new());
        let keyword_diags: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.message.contains("_recursive_"))
            .collect();
        assert_eq!(keyword_diags.len(), 1);
        assert!(keyword_diags[0].message.contains("boolean"));
        assert_eq!(
            keyword_diags[0].code,
            Some(tower_lsp::lsp_types::NumberOrString::String(
                "invalid-hydra-parameter".to_string()
            ))
        );
    }

    #[test]
    fn test_invalid_convert_value_diagnostic() {
        let mut hydra_object = build_hydra_object("InvalidTarget", Vec::new(), 0, 0, 0, false);
        hydra_object.convert = Some(HydraParameter {
            value: KeywordValue::Invalid,
            line: 1,
            key_start: 0,
            value_start: 0,
            value_end: 0,
        });
        let diagnostics = validate_hydra_keywords(&hydra_object, &HashSet::new());
        let keyword_diags: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.message.contains("_convert_"))
            .collect();
        assert_eq!(keyword_diags.len(), 1);
        assert!(
            keyword_diags[0]
                .message
                .contains("none, partial, all, object")
        );
        assert_eq!(
            keyword_diags[0].code,
            Some(tower_lsp::lsp_types::NumberOrString::String(
                "invalid-hydra-parameter".to_string()
            ))
        );
    }

    #[test]
    fn test_invalid_args_value_diagnostic() {
        let mut hydra_object = build_hydra_object("InvalidTarget", Vec::new(), 0, 0, 0, false);
        hydra_object.args = Some(HydraParameter {
            value: KeywordValue::Invalid,
            line: 1,
            key_start: 0,
            value_start: 0,
            value_end: 0,
        });
        let diagnostics = validate_hydra_keywords(&hydra_object, &HashSet::new());
        let keyword_diags: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.message.contains("_args_"))
            .collect();
        assert_eq!(keyword_diags.len(), 1);
        assert!(keyword_diags[0].message.contains("list"));
    }

    #[test]
    fn test_valid_keywords_no_diagnostics() {
        let mut hydra_object = build_hydra_object("InvalidTarget", Vec::new(), 0, 0, 0, false);
        hydra_object.recursive = Some(HydraParameter {
            value: KeywordValue::Known(true),
            line: 1,
            key_start: 0,
            value_start: 0,
            value_end: 0,
        });
        hydra_object.convert = Some(HydraParameter {
            value: KeywordValue::Known(ConvertMode::All),
            line: 2,
            key_start: 0,
            value_start: 0,
            value_end: 0,
        });
        hydra_object.args = Some(HydraParameter {
            value: KeywordValue::Known(None),
            line: 3,
            key_start: 0,
            value_start: 0,
            value_end: 0,
        });
        let diagnostics = validate_hydra_keywords(&hydra_object, &HashSet::new());
        let keyword_diags: Vec<_> = diagnostics
            .iter()
            .filter(|d| {
                d.message.contains("_recursive_")
                    || d.message.contains("_convert_")
                    || d.message.contains("_args_")
            })
            .collect();
        assert!(
            keyword_diags.is_empty(),
            "Valid keywords should produce no keyword diagnostics, got: {:?}",
            keyword_diags
        );
    }
}
