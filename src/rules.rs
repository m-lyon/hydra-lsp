//! The diagnostic rules

use std::collections::HashMap;
use std::fmt;

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString};

/// Build the `DiagnosticRule` enum and everything that maps a variant to or
/// from its string code and default severity from one list, so the variants,
/// the codes, and the "all rules" list can never fall out of step with each
/// other.
macro_rules! diagnostic_rules {
    ($($variant:ident => $code:literal, $severity:ident),+ $(,)?) => {
        /// Diagnostic rule codes for Hydrust diagnostics.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum DiagnosticRule {
            $($variant,)+
        }

        impl DiagnosticRule {
            /// Return the string code for this rule.
            pub fn as_code(&self) -> &'static str {
                match self {
                    $(DiagnosticRule::$variant => $code,)+
                }
            }

            /// The severity this rule is reported at unless configured otherwise.
            pub fn default_severity(&self) -> DiagnosticSeverity {
                match self {
                    $(DiagnosticRule::$variant => DiagnosticSeverity::$severity,)+
                }
            }

            /// Parse a rule from its string code.
            pub fn from_code(code: &str) -> Option<Self> {
                match code {
                    $($code => Some(DiagnosticRule::$variant),)+
                    _ => None,
                }
            }

            /// The rule that reports `diagnostic`.
            pub fn of(diagnostic: &Diagnostic) -> Option<Self> {
                match &diagnostic.code {
                    Some(NumberOrString::String(code)) => Self::from_code(code),
                    _ => None,
                }
            }

            /// Return all diagnostic rules.
            pub fn all() -> &'static [DiagnosticRule] {
                &[$(DiagnosticRule::$variant,)+]
            }

            /// Return the string code of every rule, in the same order as
            /// [`DiagnosticRule::all`].
            pub fn all_codes() -> &'static [&'static str] {
                &[$($code,)+]
            }
        }
    };
}

diagnostic_rules! {
    MissingArgument => "missing-argument", ERROR,
    UnknownArgument => "unknown-argument", ERROR,
    UnresolvedReference => "unresolved-reference", ERROR,
    UnresolvedImport => "unresolved-import", ERROR,
    InvalidHydraParameter => "invalid-hydra-parameter", ERROR,
    ParameterAlreadyAssigned => "parameter-already-assigned", ERROR,
    TooManyPositionalArguments => "too-many-positional-arguments", ERROR,
    PositionalOnlyParameter => "positional-only-parameter", ERROR,
    YamlSyntaxError => "yaml-syntax-error", ERROR,
    InvalidArgumentType => "invalid-argument-type", ERROR,
    MissingValue => "missing-value", WARNING,
    KwargsArgument => "kwargs-argument", HINT,
    UnresolvedDefault => "unresolved-default", ERROR,
    InvalidRuntimeContext => "invalid-runtime-context", ERROR,
    UnsupportedOverride => "unsupported-override", INFORMATION,
    NoRuntimeContext => "no-runtime-context", HINT,
    ConflictingFragment => "conflicting-fragment", WARNING,
    MissingDefault => "missing-default", WARNING,
    IncompleteRuntimeContext => "incomplete-runtime-context", HINT,
    UnclearImport => "unclear-import", INFORMATION,
    UnclearDefinition => "unclear-definition", INFORMATION,
    UnresolvedInterpolation => "unresolved-interpolation", ERROR,
    UnsupportedResolver => "unsupported-resolver", HINT,
}

impl fmt::Display for DiagnosticRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_code())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleLevel {
    Error,
    Warning,
    Information,
    Hint,
    Off,
}

impl RuleLevel {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "error" => Some(Self::Error),
            "warning" => Some(Self::Warning),
            "information" => Some(Self::Information),
            "hint" => Some(Self::Hint),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn as_name(&self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Information => "information",
            Self::Hint => "hint",
            Self::Off => "off",
        }
    }

    pub fn severity(&self) -> Option<DiagnosticSeverity> {
        match self {
            Self::Error => Some(DiagnosticSeverity::ERROR),
            Self::Warning => Some(DiagnosticSeverity::WARNING),
            Self::Information => Some(DiagnosticSeverity::INFORMATION),
            Self::Hint => Some(DiagnosticSeverity::HINT),
            Self::Off => None,
        }
    }
}

/// The configured level of each rule. A rule with no level set keeps its
/// [default severity](DiagnosticRule::default_severity).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleSeverities {
    levels: HashMap<DiagnosticRule, RuleLevel>,
}

impl RuleSeverities {
    /// Set `rule` to `level`, replacing any level set before.
    pub fn set(&mut self, rule: DiagnosticRule, level: RuleLevel) {
        self.levels.insert(rule, level);
    }

    pub fn is_off(&self, rule: DiagnosticRule) -> bool {
        self.levels.get(&rule) == Some(&RuleLevel::Off)
    }

    pub fn severity(&self, rule: DiagnosticRule) -> Option<DiagnosticSeverity> {
        match self.levels.get(&rule) {
            Some(level) => level.severity(),
            None => Some(rule.default_severity()),
        }
    }

    pub fn off_rules(&self) -> impl Iterator<Item = DiagnosticRule> + '_ {
        self.levels
            .iter()
            .filter(|(_, level)| **level == RuleLevel::Off)
            .map(|(rule, _)| *rule)
    }

    /// The configured levels as `code=level`, sorted by code.
    pub fn configured(&self) -> Vec<String> {
        let mut entries: Vec<String> = self
            .levels
            .iter()
            .map(|(rule, level)| format!("{rule}={}", level.as_name()))
            .collect();
        entries.sort();
        entries
    }

    pub fn is_empty(&self) -> bool {
        self.levels.is_empty()
    }

    /// Report each diagnostic with a rule code at its rule's configured
    /// severity, dropping those whose rule is off.
    pub fn apply(&self, diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
        diagnostics
            .into_iter()
            .filter_map(|mut diagnostic| {
                if let Some(rule) = DiagnosticRule::of(&diagnostic) {
                    diagnostic.severity = Some(self.severity(rule)?);
                }
                Some(diagnostic)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diagnostic_rule_round_trip() {
        for rule in DiagnosticRule::all() {
            let code = rule.as_code();
            let parsed = DiagnosticRule::from_code(code);
            assert_eq!(parsed, Some(*rule), "Round-trip failed for {:?}", rule);
        }
    }

    #[test]
    fn test_diagnostic_rule_from_unknown_code() {
        assert_eq!(DiagnosticRule::from_code("nonexistent-rule"), None);
    }

    fn diagnostic(code: Option<&str>, severity: DiagnosticSeverity) -> Diagnostic {
        Diagnostic {
            severity: Some(severity),
            code: code.map(|c| NumberOrString::String(c.to_string())),
            ..Default::default()
        }
    }

    #[test]
    fn test_rule_levels_round_trip() {
        for level in [
            RuleLevel::Error,
            RuleLevel::Warning,
            RuleLevel::Information,
            RuleLevel::Hint,
            RuleLevel::Off,
        ] {
            assert_eq!(RuleLevel::from_name(level.as_name()), Some(level));
        }
        assert_eq!(RuleLevel::from_name("info"), None);
    }

    #[test]
    fn test_apply_uses_the_configured_or_default_severity() {
        let mut levels = RuleSeverities::default();
        levels.set(DiagnosticRule::UnknownArgument, RuleLevel::Warning);
        levels.set(DiagnosticRule::MissingArgument, RuleLevel::Off);

        let applied = levels.apply(vec![
            diagnostic(Some("unknown-argument"), DiagnosticSeverity::ERROR),
            diagnostic(Some("missing-argument"), DiagnosticSeverity::ERROR),
            diagnostic(Some("missing-value"), DiagnosticSeverity::HINT),
            diagnostic(None, DiagnosticSeverity::HINT),
        ]);

        let severities: Vec<_> = applied.iter().map(|d| d.severity.unwrap()).collect();
        assert_eq!(
            severities,
            [
                DiagnosticSeverity::WARNING,
                DiagnosticSeverity::WARNING,
                DiagnosticSeverity::HINT,
            ]
        );
        assert!(levels.is_off(DiagnosticRule::MissingArgument));
        assert!(!levels.is_off(DiagnosticRule::UnknownArgument));
    }

    #[test]
    fn test_later_level_replaces_earlier() {
        let mut levels = RuleSeverities::default();
        levels.set(DiagnosticRule::MissingValue, RuleLevel::Off);
        levels.set(DiagnosticRule::MissingValue, RuleLevel::Error);
        assert_eq!(
            levels.severity(DiagnosticRule::MissingValue),
            Some(DiagnosticSeverity::ERROR)
        );
        assert_eq!(levels.off_rules().count(), 0);
    }
}
