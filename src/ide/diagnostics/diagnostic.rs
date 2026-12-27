//! Builds and sorts diagnostics.

use std::collections::HashSet;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

use crate::rules::DiagnosticRule;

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

pub(crate) fn diagnostic_in(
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
