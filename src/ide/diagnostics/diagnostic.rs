//! Builds and sorts diagnostics.

use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, NumberOrString, Range};

use crate::rules::DiagnosticRule;

pub(crate) const DIAGNOSTIC_SOURCE: &str = "hydrust";

/// The diagnostic of `rule` at `range`, with the default severity of the rule.
pub(crate) fn rule_diagnostic(range: Range, rule: DiagnosticRule, message: String) -> Diagnostic {
    Diagnostic {
        range,
        severity: Some(rule.default_severity()),
        code: Some(NumberOrString::String(rule.to_string())),
        source: Some(DIAGNOSTIC_SOURCE.to_string()),
        message,
        ..Default::default()
    }
}

/// The sort is stable, so diagnostics at the same position keep their emission order.
pub(crate) fn sort_by_position(diagnostics: &mut [Diagnostic]) {
    diagnostics.sort_by_key(|d| (d.range.start.line, d.range.start.character));
}

/// Sort by position, and keep one of the diagnostics with the same range and message.
pub fn sort_and_deduplicate(diagnostics: &mut Vec<Diagnostic>) {
    sort_by_position(diagnostics);
    let mut seen = HashSet::new();
    diagnostics.retain(|d| seen.insert((format!("{:?}", d.range), d.message.clone())));
}
