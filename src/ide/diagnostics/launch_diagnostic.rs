//! One diagnostic of a launch, and where it is.

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::{Diagnostic, Range};

use crate::rules::DiagnosticRule;

/// Where a diagnostic of a launch is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    File {
        path: SystemPathBuf,
        range: Range,
    },
    /// What declares the launch: a `run` directive, or the project file.
    Launch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchDiagnostic {
    pub place: Place,
    pub diagnostic: Diagnostic,
    /// Whether an argument rule or `unresolved-interpolation` reports it for the composed config.
    pub argument: bool,
}

pub(crate) fn rule_of(diagnostic: &Diagnostic) -> Option<DiagnosticRule> {
    match &diagnostic.code {
        Some(tower_lsp::lsp_types::NumberOrString::String(code)) => DiagnosticRule::from_code(code),
        _ => None,
    }
}
