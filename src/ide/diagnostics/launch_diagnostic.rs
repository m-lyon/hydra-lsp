//! One diagnostic of a launch, and where it is.

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::{Diagnostic, Range};

use crate::rules::DiagnosticRule;
use crate::yaml::document::{Document, parsed_yaml};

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

impl LaunchDiagnostic {
    /// The diagnostic at `range`, where `doc` declares the launch. `None` if the header of `doc`
    /// ignores its rule.
    pub fn declared(
        &self,
        db: &dyn ty_python_semantic::Db,
        doc: Document,
        range: Range,
    ) -> Option<Diagnostic> {
        let parsed = parsed_yaml(db, doc);
        let header = parsed.result().map(|parsed| &parsed.file_suppressions);
        let is_ignored = header.is_ok_and(|header| {
            rule_of(&self.diagnostic).is_some_and(|rule| header.contains(&rule))
        });
        (!is_ignored).then(|| Diagnostic {
            range,
            ..self.diagnostic.clone()
        })
    }
}

pub(crate) fn rule_of(diagnostic: &Diagnostic) -> Option<DiagnosticRule> {
    match &diagnostic.code {
        Some(tower_lsp::lsp_types::NumberOrString::String(code)) => DiagnosticRule::from_code(code),
        _ => None,
    }
}
